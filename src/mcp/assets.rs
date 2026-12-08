//! Asset upload for agents: put a real image, mesh, audio or model on the
//! person's Roblox account and, when asked, set it on an instance in the open
//! place. It ends where the file actually is: either an asset id that Roblox
//! returned, or the real refusal (not signed in, Roblox rejecting the type,
//! moderation), never a "started" stub.

use std::path::PathBuf;

use rbx_dom_weak::types::Ref;
use rbx_dom_weak::ustr;
use serde_json::{json, Value as J};

use super::server::ToolResult;
use super::settings::Group;
use super::tools::ToolDef;
use super::Step;
use crate::app::Editor;

type R<T> = Result<T, String>;

pub static TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "upload_asset",
        group: Group::Account,
        write: true,
        doc_write: false,
        description: "Uploads a local file to the person's Roblox account and returns the asset id, or the real error. asset_type: Image (png/jpg/webp/bmp/tga), Mesh (fbx), Audio (ogg/mp3/wav/flac), Model (rbxm/rbxmx) or Animation. With apply_to, the asset is also set on that instance: Decal/Texture/ImageLabel/Sound/MeshPart/ParticleEmitter pick the right property, or name one with property. Needs the person signed in in the app: without a session it says so and uploads nothing.",
        props: r#"{"file": {"type": "string", "description": "Path to the file, as the person's machine sees it"},
            "asset_type": {"enum": ["Image", "Mesh", "Audio", "Model", "Animation"]},
            "name": {"type": "string", "description": "Asset name on Roblox (default: the file name)"},
            "description": {"type": "string"},
            "group_id": {"type": "integer", "description": "Upload under this group instead of the person's account"},
            "apply_to": {"type": "string", "description": "Instance path to set the asset on, e.g. Workspace.Sign.Decal"},
            "property": {"type": "string", "description": "Property to set (default: picked from the class)"}}"#,
        required: &["file", "asset_type"],
    },
    ToolDef {
        name: "asset_info",
        group: Group::Read,
        write: false,
        doc_write: false,
        description: "Which asset a property points at: reads a Decal.Texture, Sound.SoundId, MeshPart.MeshId, ImageLabel.Image (or the property you name) and returns the asset id and the rbxassetid:// form.",
        props: r#"{"path": {"type": "string", "description": "An instance path as GetFullName gives it (\"Workspace.Sign.Decal\"), or an id from get_tree"}, "property": {"type": "string", "description": "Which property to read (default: picked from the class)"}}"#,
        required: &["path"],
    },
];

fn mime_for(path: &std::path::Path) -> (&'static str, &'static str) {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => ("image/png", "Image"),
        "jpg" | "jpeg" => ("image/jpeg", "Image"),
        "webp" => ("image/webp", "Image"),
        "bmp" => ("image/bmp", "Image"),
        "tga" => ("image/x-tga", "Image"),
        "ogg" => ("audio/ogg", "Audio"),
        "mp3" => ("audio/mpeg", "Audio"),
        "wav" => ("audio/wav", "Audio"),
        "flac" => ("audio/flac", "Audio"),
        "fbx" => ("model/fbx", "Mesh"),
        "rbxm" => ("model/x-rbxm", "Model"),
        "rbxmx" => ("model/x-rbxmx", "Model"),
        "glb" => ("model/gltf-binary", "Mesh"),
        "rbxmxm" => ("model/x-rbxm", "Model"),
        _ => ("application/octet-stream", ""),
    }
}

/// The property an instance takes an asset in, by class.
pub(crate) fn asset_property(class: &str) -> Option<&'static str> {
    Some(match class {
        "Decal" | "Texture" | "ParticleEmitter" | "Beam" | "Trail" => "Texture",
        "ImageLabel" | "ImageButton" => "Image",
        "Sound" => "SoundId",
        "MeshPart" => "MeshId",
        "SpecialMesh" => "MeshId",
        "Sky" => "SkyboxBk",
        _ => return None,
    })
}

/// One upload's arguments, checked: everything an upload needs, so it can
/// run where the editor's frame is not (the tunnel thread, in the
/// background).
pub(crate) struct UploadRequest {
    pub asset_type: String,
    pub name: String,
    pub desc: String,
    pub group: Option<u64>,
    pub file_name: String,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
    pub size: u64,
}

pub(crate) fn upload_request(a: &J) -> R<UploadRequest> {
    let file = PathBuf::from(a.get("file").and_then(|v| v.as_str()).ok_or("file: a path")?);
    if !file.is_file() {
        return Err(format!("{} is not a file", file.display()));
    }
    let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    if size > 60 * 1024 * 1024 {
        return Err(format!("{} is {} MB; Roblox takes up to about 20 MB for images and audio, and larger uploads fail there too. Shrink it first.", file.display(), size / (1024 * 1024)));
    }
    let (mime, guessed) = mime_for(&file);
    let asset_type = a.get("asset_type").and_then(|v| v.as_str()).unwrap_or(guessed).to_string();
    if asset_type.is_empty() {
        return Err(format!("asset_type is needed: {} has no type I recognise", file.display()));
    }
    let name = a
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "asset".into()));
    let desc = a.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let group = a.get("group_id").and_then(|v| v.as_u64()).filter(|g| *g > 0);
    let file_name = file.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "asset".into());
    let bytes = std::fs::read(&file).map_err(|e| format!("{} could not be read: {e}", file.display()))?;
    Ok(UploadRequest { asset_type, name, desc, group, file_name, mime, bytes, size })
}

/// Uploads one file and answers with the asset id, or the real refusal.
pub(crate) fn upload_with(api: &rustudio_account::CloudApi, r: &UploadRequest) -> R<J> {
    let id = api.upload_asset(&r.asset_type, &r.name, &r.desc, r.group, &r.file_name, r.mime, &r.bytes).map_err(|e| e.0)?;
    Ok(json!({ "ok": true, "asset_id": id, "asset_type": r.asset_type, "name": r.name, "bytes": r.size,
               "url": format!("rbxassetid://{id}") }))
}

impl Editor {
    pub(crate) fn mcp_asset_call(&mut self, tool: &str, a: &J) -> R<Step> {
        match tool {
            "upload_asset" => {
                let req = upload_request(a)?;
                let apply = match a.get("apply_to").and_then(|v| v.as_str()) {
                    Some(p) => {
                        let r = self.mcp_resolve(p)?;
                        let class = self.game.doc.class_of(r).ok_or("gone")?.to_string();
                        let prop = match a.get("property").and_then(|v| v.as_str()) {
                            Some(p) => p.to_string(),
                            None => asset_property(&class)
                                .map(str::to_string)
                                .ok_or_else(|| format!("{class} has no obvious asset property: pass property (e.g. \"Texture\", \"SoundId\", \"MeshId\")"))?,
                        };
                        Some((r, prop))
                    }
                    None => None,
                };
                let slot = self.mcp_cloud_job(move |api| upload_with(&api, &req));
                Ok(Step::Wait(super::Op::Upload { slot, apply }, std::time::Duration::from_secs(180)))
            }
            "asset_info" => {
                let r = self.mcp_resolve(a.get("path").and_then(|v| v.as_str()).ok_or("path: an instance")?)?;
                let class = self.game.doc.class_of(r).ok_or("gone")?.to_string();
                let prop = match a.get("property").and_then(|v| v.as_str()) {
                    Some(p) => p.to_string(),
                    None => asset_property(&class).map(str::to_string).unwrap_or_else(|| "Texture".into()),
                };
                let v = self.game.doc.prop(r, &prop);
                let text = match &v {
                    Some(rbx_dom_weak::types::Variant::String(s)) => s.clone(),
                    Some(other) => format!("{other:?}"),
                    None => String::new(),
                };
                let id = text.rsplit('/').next().filter(|s| s.chars().all(|c| c.is_ascii_digit())).map(|s| s.to_string());
                Ok(ToolResult::json(&json!({
                    "path": crate::mcp::tree::path(&self.game.doc, r), "class": class, "property": prop,
                    "value": text, "asset_id": id,
                }))
                .into())
            }
            _ => Err(format!("Unknown asset tool {tool}")),
        }
    }

    pub(crate) fn mcp_poll_assets(&mut self, op: &mut super::Op) -> Option<ToolResult> {
        let super::Op::Upload { slot, apply } = op else { return None };
        let r = slot.lock().ok()?.take()?;
        match r {
            Err(e) => Some(ToolResult::error(e)),
            Ok(mut v) => {
                if let Some((r, prop)) = apply.as_ref() {
                    let id = v.get("asset_id").and_then(|i| i.as_u64()).unwrap_or(0);
                    let url = format!("rbxassetid://{id}");
                    self.game.doc.set_props("Upload asset (MCP)", vec![(*r, ustr(prop), rbx_dom_weak::types::Variant::String(url.clone()))], None);
                    v["applied"] = json!({ "path": crate::mcp::tree::path(&self.game.doc, *r), "property": prop, "value": url });
                }
                Some(ToolResult::json(&v))
            }
        }
    }

    pub(crate) fn mcp_assets_timeout(&self, op: &super::Op) -> ToolResult {
        match op {
            super::Op::Upload { .. } => ToolResult::error("The upload did not finish in time. If Roblox did accept the file, the asset is set on the instance the moment rustudio runs another frame, so check with asset_info or get_properties before uploading it again; the Creator Dashboard shows the asset if it landed."),
            _ => ToolResult::error("timed out"),
        }
    }
}
