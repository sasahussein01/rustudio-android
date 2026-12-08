//! Roblox account tools for the MCP server (the "account" group, off by
//! default): list experiences and places, list versions, create a place in
//! an experience, and save / publish for real. A save or publish waits for
//! Roblox and returns the version number and place id, or the real error
//! (conflict, signed out, refused), never a "triggered" stub.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustudio_account::VersionType;
use serde_json::{json, Value as J};

use super::server::ToolResult;
use super::settings::Group;
use super::tools::ToolDef;
use super::Step;
use crate::app::Editor;

type R<T> = Result<T, String>;
pub(crate) type Slot = Arc<Mutex<Option<R<J>>>>;

/// Where a save is: waiting for a place to be created, or for the upload.
pub(crate) enum SaveStage {
    Creating(Slot),
    Uploading,
}

const SIGNED_OUT: &str = "Not signed in to Roblox in rustudio. A person has to sign in once in the app (top bar > Account); the agent never sees the cookie.";

macro_rules! ctool {
    ($name:literal, $write:literal, $desc:literal, $props:expr, [$($req:literal),*]) => {
        ToolDef { name: $name, group: Group::Account, write: $write, doc_write: false, description: $desc, props: $props, required: &[$($req),*] }
    };
}

pub static TOOLS: &[ToolDef] = &[
    ctool!("cloud_list_experiences", false,
        "Lists the experiences (universes) of the signed-in Roblox account: id, name, root place id, creator. Needs the person to be signed in in the app.",
        r#"{}"#, []),
    ctool!("cloud_list_places", false,
        "Lists the places of one experience: place id, name, description.",
        r#"{"universe_id": {"type": "integer"}}"#, ["universe_id"]),
    ctool!("cloud_versions", false,
        "Lists a place's saved versions on Roblox: version number, time, whether published.",
        r#"{"place_id": {"type": "integer"}}"#, ["place_id"]),
    ctool!("cloud_create_place", true,
        "Creates a new place inside an existing experience (Roblox does not let this app create a whole new experience). Returns the new place id. Use save_to_roblox / publish_to_roblox with that place_id and universe_id to upload the open place into it.",
        r#"{"universe_id": {"type": "integer"}, "name": {"type": "string"}, "description": {"type": "string"}}"#, ["universe_id", "name"]),
];

const SAVE_PROPS: &str = r#"{"universe_id": {"type": "integer", "description": "Needed when the open place is not linked to Roblox yet (with place_id, or with create_place_name)"},
    "place_id": {"type": "integer", "description": "Existing place to upload into (a place not linked to Roblox yet, or a different place than the linked one)"},
    "create_place_name": {"type": "string", "description": "Create a new place with this name in universe_id first, then upload into it"},
    "overwrite": {"type": "boolean", "description": "Replace a newer version on Roblox. Default false: a newer server version is reported as a conflict"},
    "allow_local_copy": {"type": "boolean", "description": "The open place is a local copy of a Team Create place; saving writes to the original. Default false"}}"#;

pub static SAVE_TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "save_to_roblox",
        group: Group::Account,
        write: true,
        doc_write: false,
        description: "Saves the open place to Roblox as a new Saved version and waits for the result: returns place_id, universe_id and the version number, or the real error (signed out, version conflict, refused). A place not linked to Roblox needs universe_id plus place_id, or universe_id plus create_place_name (a new place in that experience).",
        props: SAVE_PROPS,
        required: &[],
    },
    ToolDef {
        name: "publish_to_roblox",
        group: Group::Account,
        write: true,
        doc_write: false,
        description: "Publishes the open place to Roblox (a Published version, live for players) and waits for the result: place_id, universe_id, version, or the real error. Same arguments as save_to_roblox. No dialog is opened.",
        props: SAVE_PROPS,
        required: &[],
    },
];

fn id(a: &J, k: &str) -> Option<u64> {
    a.get(k).and_then(|v| v.as_u64()).filter(|v| *v > 0)
}

impl Editor {
    pub(crate) fn mcp_cloud_call(&mut self, tool: &str, a: &J) -> R<Step> {
        match tool {
            "cloud_list_experiences" => Ok(self.mcp_cloud_wait(|api| {
                let list = api.my_experiences().map_err(|e| e.0)?;
                Ok(json!({ "experiences": list.iter().map(|e| json!({
                    "universe_id": e.id, "name": e.name, "root_place_id": e.root_place_id,
                    "creator": e.creator_name, "creator_id": e.creator_id, "updated": e.updated, "team_create": e.team_create })).collect::<Vec<_>>() }))
            })),
            "cloud_list_places" => {
                let u = id(a, "universe_id").ok_or("universe_id: a positive integer")?;
                Ok(self.mcp_cloud_wait(move |api| {
                    let p = api.places(u).map_err(|e| e.0)?;
                    Ok(json!({ "universe_id": u, "places": p.iter().map(|p| json!({ "place_id": p.id, "name": p.name, "description": p.description })).collect::<Vec<_>>() }))
                }))
            }
            "cloud_versions" => {
                let p = id(a, "place_id").ok_or("place_id: a positive integer")?;
                Ok(self.mcp_cloud_wait(move |api| {
                    let v = api.versions(p).map_err(|e| e.0)?;
                    Ok(json!({ "place_id": p, "versions": v.iter().map(|v| json!({ "version": v.version, "created": v.created, "published": v.published, "kind": v.kind })).collect::<Vec<_>>() }))
                }))
            }
            "cloud_create_place" => {
                let u = id(a, "universe_id").ok_or("universe_id: a positive integer")?;
                let name = a.get("name").and_then(|v| v.as_str()).filter(|n| !n.trim().is_empty()).ok_or("name: a non-empty string")?.to_string();
                let desc = a.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string();
                Ok(self.mcp_cloud_wait(move |api| {
                    let o = api.create_place_with_outcome(u, &name, &desc).map_err(|e| e.0)?;
                    Ok(json!({ "created": true, "universe_id": u, "place_id": o.place_id, "name": name, "warning": o.patch_warning }))
                }))
            }
            "save_to_roblox" | "publish_to_roblox" => {
                let vt = if tool == "publish_to_roblox" { VersionType::Published } else { VersionType::Saved };
                let overwrite = a.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false);
                let local = a.get("allow_local_copy").and_then(|v| v.as_bool()).unwrap_or(false);
                let baseline = self.cloud.last_saved;
                let linked = self.game.doc.cloud.is_some() || self.live_team_create_ids().is_some();
                let (u, p) = (id(a, "universe_id"), id(a, "place_id"));
                let new_name = a.get("create_place_name").and_then(|v| v.as_str()).filter(|n| !n.trim().is_empty()).map(str::to_string);
                if let Some(name) = new_name {
                    let u = u.ok_or("create_place_name needs universe_id (the experience to create the place in)")?;
                    self.mcp_cloud_precheck()?;
                    let slot = self.mcp_cloud_job(move |api| {
                        let o = api.create_place_with_outcome(u, &name, "").map_err(|e| e.0)?;
                        Ok(json!({ "place_id": o.place_id, "warning": o.patch_warning }))
                    });
                    return Ok(Step::Wait(super::Op::CloudSave { stage: SaveStage::Creating(slot), vt, overwrite, local, universe: u, baseline }, Duration::from_secs(150)));
                }
                if !linked && (u.is_none() || p.is_none()) {
                    return Err("This place is not linked to Roblox yet. Pass universe_id and place_id (an existing place; cloud_list_places lists them), or universe_id and create_place_name to create a new place first.".into());
                }
                self.mcp_cloud_save_begin(u, p, vt, overwrite, local)?;
                Ok(Step::Wait(super::Op::CloudSave { stage: SaveStage::Uploading, vt, overwrite, local, universe: u.unwrap_or(0), baseline }, Duration::from_secs(150)))
            }
            _ => Err(format!("Unknown cloud tool {tool}")),
        }
    }

    fn mcp_cloud_precheck(&self) -> R<()> {
        if self.game.account.shared_client().is_none() {
            return Err(SIGNED_OUT.into());
        }
        Ok(())
    }

    fn mcp_cloud_wait(&mut self, f: impl FnOnce(rustudio_account::CloudApi) -> R<J> + Send + 'static) -> Step {
        let slot = self.mcp_cloud_job(f);
        Step::Wait(super::Op::Cloud { slot }, Duration::from_secs(60))
    }

    pub(crate) fn mcp_poll_cloud(&mut self, op: &mut super::Op) -> Option<ToolResult> {
        match op {
            super::Op::Cloud { slot } => {
                let r = slot.lock().ok()?.take()?;
                Some(match r {
                    Ok(v) => ToolResult::json(&v),
                    Err(e) => ToolResult::error(e),
                })
            }
            super::Op::CloudSave { stage, vt, overwrite, local, universe, baseline } => {
                if let SaveStage::Creating(slot) = stage {
                    let r = slot.lock().ok()?.take()?;
                    match r {
                        Err(e) => return Some(ToolResult::error(format!("Creating the place failed: {e}"))),
                        Ok(v) => {
                            let place = v.get("place_id").and_then(|p| p.as_u64()).unwrap_or(0);
                            if let Err(e) = self.mcp_cloud_save_begin(Some(*universe), Some(place), *vt, *overwrite, *local) {
                                return Some(ToolResult::error(format!("The place was created (place_id {place} in universe {universe}) but the upload could not start: {e}")));
                            }
                            *stage = SaveStage::Uploading;
                            return None;
                        }
                    }
                }
                if self.cloud_upload_pending() {
                    return None;
                }
                Some(self.mcp_cloud_save_result(*vt, *baseline))
            }
            _ => None,
        }
    }

    fn mcp_cloud_save_result(&mut self, vt: VersionType, baseline: Option<(u64, VersionType)>) -> ToolResult {
        let word = if vt == VersionType::Published { "Publish" } else { "Save" };
        if let Some(c) = self.cloud.conflict.as_ref() {
            let mut r = ToolResult::json(&json!({ "ok": false, "error": format!("{word} refused: Roblox has a newer version (this window opened {}, server has {}). Pass overwrite:true to replace it, or reopen the place to merge.", c.opened, c.server), "opened_version": c.opened, "server_version": c.server }));
            r.is_error = true;
            return r;
        }
        if let Some(e) = self.cloud.save_error.clone() {
            return ToolResult::error(format!("{word} to Roblox failed: {e}"));
        }
        match self.cloud.last_saved {
            Some((version, kind)) if Some((version, kind)) != baseline => {
                let o = self.game.doc.cloud.as_ref();
                let mut body = json!({
                    "ok": true, "action": if kind == VersionType::Published { "published" } else { "saved" },
                    "version": version,
                    "place_id": o.map(|o| o.place_id), "universe_id": o.map(|o| o.universe_id), "place_name": o.map(|o| o.name.clone()),
                    "warning": self.cloud.avatar_sync_warning.clone(),
                });
                // A live Team Create place uploads the server's copy: an agent
                // that edited scripts must know its drafts are not in it.
                if self.live_team_create_ids().is_some() {
                    body["note"] = json!("The open place is a live Team Create session, so Roblox received the server's copy. Uncommitted script drafts are not in it: call team_create_commit_drafts, then team_create_wait, then save again if you changed scripts.");
                }
                ToolResult::json(&body)
            }
            _ => ToolResult::error(format!("{word} to Roblox ended without a recorded result. read_output has the details (look for \"Roblox upload\" lines).")),
        }
    }

    pub(crate) fn mcp_cloud_timeout(&self, op: &super::Op) -> ToolResult {
        match op {
            super::Op::CloudSave { .. } => ToolResult::error("Roblox didn't answer within 2.5 minutes. The upload may still finish; check cloud_versions for the place before retrying."),
            _ => ToolResult::error("Roblox didn't answer within a minute."),
        }
    }
}
