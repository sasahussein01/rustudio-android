//! The MCP transport: Streamable HTTP (MCP 2025-06-18) on 127.0.0.1 only.
//!
//! `POST /mcp` takes one JSON-RPC message and answers with one JSON
//! response (`application/json`; notifications get 202). No server-sent
//! events: every tool answers its own call, and the tool list doesn't
//! change (a disabled group's tools fail with a message instead). `GET
//! /mcp` is 405 as the spec allows; `DELETE /mcp` ends a client's session.
//!
//! Every request needs `Authorization: Bearer <token>` (unless the person
//! turned the token off) and, when the browser sends an Origin, a localhost
//! one (DNS rebinding). Tool calls are handed to the editor's UI thread
//! ([`Job`]) and the connection's thread waits for the answer; the editor
//! runs them between frames (src/mcp/exec.rs).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value as J};

pub const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_BODY: usize = 64 << 20;
/// How long a connection's thread waits for the editor to answer a call.
const CALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long a call waits for a frame while the app is in the background:
/// long enough for a woken frame, short enough to answer the client before
/// its own timeout.
const BG_CALL_TIMEOUT: Duration = Duration::from_secs(8);
/// A client not heard from for this long no longer counts as connected.
pub const CLIENT_IDLE: Duration = Duration::from_secs(10 * 60);

/// A tool's answer: MCP content items and whether it failed.
#[derive(Clone, Debug)]
pub struct ToolResult {
    pub content: Vec<J>,
    pub is_error: bool,
}

impl ToolResult {
    pub fn text(t: impl Into<String>) -> Self {
        ToolResult { content: vec![json!({ "type": "text", "text": t.into() })], is_error: false }
    }
    pub fn json(v: &J) -> Self {
        Self::text(serde_json::to_string_pretty(v).unwrap_or_default())
    }
    pub fn error(t: impl Into<String>) -> Self {
        ToolResult { content: vec![json!({ "type": "text", "text": t.into() })], is_error: true }
    }
    /// The first text item (for the activity log).
    pub fn summary(&self) -> String {
        self.content
            .iter()
            .find_map(|c| c.get("text").and_then(|t| t.as_str()).map(String::from))
            .or_else(|| self.content.first().map(|c| format!("[{}]", c["type"].as_str().unwrap_or("?"))))
            .unwrap_or_default()
    }
}

/// A tool call for the UI thread.
pub struct Job {
    pub tool: String,
    pub args: J,
    /// Set when the caller gave up (its wait ran out): the call must not run.
    pub cancel: Arc<AtomicBool>,
    /// The client's name (initialize's clientInfo), for the activity log.
    pub client: String,
    /// "master" (the window's own token), or the id of the agent link used.
    pub key: String,
    pub reply: Sender<ToolResult>,
}

#[derive(Clone, Debug)]
pub struct ClientInfo {
    pub name: String,
    pub last_seen: Instant,
}

/// An agent link as the connection threads see it.
#[derive(Clone, Debug)]
pub struct KeyAuth {
    pub id: String,
    pub label: String,
    pub token: String,
    pub expires: Option<u64>,
    pub revoked: bool,
}

/// Calls per second one link may make, and its burst.
const RATE_PER_SEC: f64 = 20.0;
const RATE_BURST: f64 = 40.0;

/// What the connection threads and the editor share.
#[derive(Default)]
pub struct Shared {
    pub keys: Vec<KeyAuth>,
    /// Token bucket per principal: (tokens, last refill).
    pub buckets: HashMap<String, (f64, Instant)>,
    pub token: String,
    pub require_token: bool,
    /// MCP sessions by Mcp-Session-Id.
    pub clients: HashMap<String, ClientInfo>,
    pub ctx: Option<egui::Context>,
    pub info: J,
    /// What the link can say about itself without the editor's frame.
    pub bg: BgStatus,
    /// Writes queued while no frame was running: the editor adopts them.
    pub inbox: Vec<super::queue::Queued>,
    /// Saves and publishes done on the tunnel thread, for the editor to absorb.
    pub saved: Vec<super::bgsave::SavedNote>,
}

/// The agent link's own state, kept current by the panel every frame so
/// `tunnel_status` and `read_errors` can answer while the app is in the
/// background and the editor's window is gone.
#[derive(Default, Clone)]
pub struct BgStatus {
    /// When this process started serving: the uptime base.
    pub started: Option<Instant>,
    pub link: Option<String>,
    pub permanent_link: Option<String>,
    pub tunnel_running: bool,
    pub tunnel_error: Option<String>,
    pub relay_registered: bool,
    pub relay_error: Option<String>,
    pub last_check_at: Option<Instant>,
    pub last_check_ok: bool,
    pub foreground: bool,
    pub calls: u64,
    pub last_call: Option<Instant>,
    /// The tool groups open in the window, so a background answer respects
    /// the same switches a foreground call does.
    pub groups: Vec<&'static str>,
    /// Whether this window asks the person before writes: then a write cannot
    /// be answered in the background, where nobody can allow it.
    pub ask_writes: bool,
    /// Each active agent link and the groups it was made with.
    pub key_groups: Vec<(String, Vec<&'static str>)>,
    /// Calls refused because the editor's window was gone: (tool, when).
    pub refused: Vec<(String, Instant)>,
    /// The Output panel's errors, and errors plus warnings, as last seen by
    /// the editor.
    pub errors: Vec<J>,
    pub errors_with_warnings: Vec<J>,
    pub errors_next: u64,
    pub errors_at: Option<Instant>,
    /// A warm copy of the document for the read tools, and the revision the
    /// editor last saw: the stamp in every snapshot answer comes from these.
    pub snap: Option<Arc<super::snapshot::Snap>>,
    pub live_revision: u64,
    /// The open place is a live Team Create session.
    pub live_tc: bool,
    /// The Output panel's lines as last seen by the editor: (seq, at, kind,
    /// text). read_output answers from these in the background.
    pub out: Vec<(u64, String, &'static str, String)>,
    pub out_next: u64,
    pub out_at: Option<Instant>,
}

impl Shared {
    /// Clients heard from lately.
    pub fn connected(&self) -> Vec<ClientInfo> {
        let mut v: Vec<ClientInfo> = self.clients.values().filter(|c| c.last_seen.elapsed() < CLIENT_IDLE).cloned().collect();
        v.sort_by_key(|c| std::cmp::Reverse(c.last_seen));
        v
    }
}

pub struct Server {
    pub port: u16,
    pub jobs: Receiver<Job>,
    pub shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wake the accept loop so it sees the stop.
        let _ = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), Duration::from_millis(200));
    }
}

impl Server {
    /// Listens on 127.0.0.1:`port`, or the next free one of `tries` ports.
    pub fn start(port: u16, tries: u16, shared: Arc<Mutex<Shared>>) -> Result<Server, String> {
        let mut last = String::new();
        for p in port..port.saturating_add(tries.max(1)) {
            match TcpListener::bind(("127.0.0.1", p)) {
                Ok(listener) => return Ok(Self::serve(listener, p, shared)),
                Err(e) => last = format!("127.0.0.1:{p}: {e}"),
            }
        }
        Err(format!("no free port from {port} ({last})"))
    }

    fn serve(listener: TcpListener, port: u16, shared: Arc<Mutex<Shared>>) -> Server {
        let (tx, jobs) = channel::<Job>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let shared2 = shared.clone();
        let _ = std::thread::Builder::new().name("mcp-listen".into()).spawn(move || {
            for stream in listener.incoming() {
                if stop2.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (tx, shared, stop) = (tx.clone(), shared2.clone(), stop2.clone());
                let _ = std::thread::Builder::new().name("mcp-conn".into()).spawn(move || connection(stream, &tx, &shared, &stop));
            }
        });
        log::info!("MCP server listening on 127.0.0.1:{port}");
        Server { port, jobs, shared, stop }
    }
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn read_request(r: &mut BufReader<TcpStream>) -> Result<Option<Request>, String> {
    let mut line = String::new();
    if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).map_err(|e| e.to_string())? == 0 {
            return Ok(None);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        if headers.len() > 100 {
            return Err("too many headers".into());
        }
    }
    let mut req = Request { method, path, headers, body: Vec::new() };
    if req.header("transfer-encoding").is_some_and(|t| t.eq_ignore_ascii_case("chunked")) {
        loop {
            let mut size = String::new();
            r.read_line(&mut size).map_err(|e| e.to_string())?;
            let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16).map_err(|e| e.to_string())?;
            if req.body.len() + n > MAX_BODY {
                return Err("body too large".into());
            }
            let start = req.body.len();
            req.body.resize(start + n, 0);
            r.read_exact(&mut req.body[start..]).map_err(|e| e.to_string())?;
            let mut crlf = String::new();
            r.read_line(&mut crlf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
        }
    } else if let Some(n) = req.header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if n > MAX_BODY {
            return Err("body too large".into());
        }
        req.body.resize(n, 0);
        r.read_exact(&mut req.body).map_err(|e| e.to_string())?;
    }
    Ok(Some(req))
}

fn respond(out: &mut TcpStream, status: &str, headers: &[(&str, String)], body: &[u8]) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n", body.len());
    for (k, v) in headers {
        head += &format!("{k}: {v}\r\n");
    }
    head += "\r\n";
    out.write_all(head.as_bytes())?;
    out.write_all(body)?;
    out.flush()
}

/// An Origin a page on this machine sends (or none: not a browser).
pub fn origin_allowed(origin: Option<&str>) -> bool {
    let Some(o) = origin else { return true };
    let host = o.split("://").nth(1).unwrap_or(o);
    let host = host.split('/').next().unwrap_or(host);
    let host = if host.starts_with('[') { host.split(']').next().map(|h| &h[1..]).unwrap_or(host) } else { host.split(':').next().unwrap_or(host) };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Whether the request carries the token (constant-time compare).
pub fn token_ok(header: Option<&str>, token: &str) -> bool {
    let Some(h) = header else { return false };
    let given = h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")).unwrap_or(h).trim();
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// The MCP endpoint's paths: `/`, `/mcp` and `/mcp/<token>`. None for any
/// other path, else the token the path carries, if it does.
fn endpoint(path: &str) -> Option<Option<&str>> {
    match path {
        "/" | "/mcp" => Some(None),
        _ => path.strip_prefix("/mcp/").filter(|t| !t.is_empty() && !t.contains('/')).map(Some),
    }
}

fn connection(stream: TcpStream, tx: &Sender<Job>, shared: &Arc<Mutex<Shared>>, stop: &AtomicBool) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let Ok(mut out) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let req = match read_request(&mut reader) {
            Ok(Some(r)) => r,
            Ok(None) => return,
            Err(e) => {
                let _ = respond(&mut out, "400 Bad Request", &[("Content-Type", "text/plain".into())], e.as_bytes());
                return;
            }
        };
        let close = req.header("connection").is_some_and(|c| c.eq_ignore_ascii_case("close"));
        if handle(&req, &mut out, tx, shared).is_err() || close {
            return;
        }
    }
}

fn handle(req: &Request, out: &mut TcpStream, tx: &Sender<Job>, shared: &Arc<Mutex<Shared>>) -> std::io::Result<()> {
    let path = req.path.split('?').next().unwrap_or("");
    let origin = req.header("origin").map(String::from);
    if !origin_allowed(origin.as_deref()) {
        return respond(out, "403 Forbidden", &[], b"Origin not allowed");
    }
    if req.method == "OPTIONS" {
        let mut cors = vec![
            ("Access-Control-Allow-Methods", "POST, DELETE, OPTIONS".to_string()),
            ("Access-Control-Allow-Headers", "Content-Type, Authorization, Mcp-Session-Id".to_string()),
            ("Access-Control-Expose-Headers", "Mcp-Session-Id".to_string()),
        ];
        if let Some(o) = origin {
            cors.push(("Access-Control-Allow-Origin", o));
        }
        return respond(out, "204 No Content", &cors, b"");
    }
    let (token, require) = {
        let s = shared.lock().unwrap();
        (s.token.clone(), s.require_token)
    };
    // Unknown paths are 404 before the token check, so a client probing for
    // OAuth metadata (/.well-known/...) isn't told to sign in.
    let Some(url_token) = endpoint(path) else {
        return respond(out, "404 Not Found", &[], b"not found");
    };
    // The token comes in the header, or as /mcp/<token> for clients that
    // can't send one (Claude's custom connectors with "No sign-in").
    let auth = req.header("authorization");
    let mut principal = String::from("master");
    let mut principal_label = String::new();
    if require && !token_ok(auth, &token) && !token_ok(url_token, &token) {
        let found = {
            let s = shared.lock().unwrap();
            let now = super::settings::unix_now();
            let hit = s.keys.iter().find(|k| token_ok(auth, &k.token) || token_ok(url_token, &k.token)).cloned();
            hit.map(|k| (k.clone(), !k.revoked && k.expires.is_none_or(|e| now < e)))
        };
        match found {
            Some((k, true)) => {
                principal = k.id;
                principal_label = k.label;
            }
            Some((_, false)) => {
                return respond(
                    out,
                    "401 Unauthorized",
                    &[("Content-Type", "application/json".into())],
                    br#"{"error":"rustudio MCP: this link was revoked or has expired. Ask the person to make a new agent link in the MCP panel."}"#,
                );
            }
            None => {
                return respond(
            out,
            "401 Unauthorized",
            &[("Content-Type", "application/json".into()), ("WWW-Authenticate", "Bearer".into())],
            br#"{"error":"rustudio MCP: missing or wrong token (Authorization: Bearer <token>; the MCP panel in rustudio's top bar shows it)"}"#,
                );
            }
        }
    }
    let allowed = {
        // A token bucket per link: a runaway agent loop gets 429, not a frozen editor.
        let mut s = shared.lock().unwrap();
        let now = Instant::now();
        let b = s.buckets.entry(principal.clone()).or_insert((RATE_BURST, now));
        b.0 = (b.0 + now.duration_since(b.1).as_secs_f64() * RATE_PER_SEC).min(RATE_BURST);
        b.1 = now;
        if b.0 >= 1.0 {
            b.0 -= 1.0;
            true
        } else {
            false
        }
    };
    if !allowed {
        return respond(out, "429 Too Many Requests", &[("Retry-After", "1".into()), ("Content-Type", "application/json".into())], br#"{"error":"rustudio MCP: too many calls per second on this link; wait a second and retry"}"#);
    }
    let session = req.header("mcp-session-id").map(String::from);
    match req.method.as_str() {
        "GET" => respond(out, "405 Method Not Allowed", &[("Allow", "POST, DELETE".into())], b""),
        "DELETE" => {
            if let Some(id) = session {
                shared.lock().unwrap().clients.remove(&id);
            }
            respond(out, "200 OK", &[], b"")
        }
        "POST" => {
            let msg: J = match serde_json::from_slice(&req.body) {
                Ok(m) => m,
                Err(e) => {
                    let body = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("Parse error: {e}") } });
                    return respond(out, "400 Bad Request", &[("Content-Type", "application/json".into())], body.to_string().as_bytes());
                }
            };
            // A JSON-RPC batch: an array of messages, answered with an array.
            let batch = msg.is_array();
            let msgs: Vec<J> = match msg {
                J::Array(v) => v,
                other => vec![other],
            };
            let client = session
                .as_ref()
                .and_then(|id| {
                    let mut s = shared.lock().unwrap();
                    let c = s.clients.get_mut(id)?;
                    c.last_seen = Instant::now();
                    Some(c.name.clone())
                })
                .unwrap_or_else(|| "client".into());
            let info = shared.lock().unwrap().info.clone();
            let who = if principal_label.is_empty() { client.clone() } else { format!("{principal_label}/{client}") };
            let mut call = |tool: &str, args: J| call_editor(tx, shared, tool, args, &who, &principal);
            let mut responses: Vec<J> = Vec::new();
            let mut new_session: Option<String> = None;
            for m in &msgs {
                let reply = handle_message(m, &info, &mut call);
                if let Some(name) = reply.initialized {
                    new_session = Some(name);
                }
                if let Some(r) = reply.response {
                    responses.push(r);
                }
            }
            let mut headers = vec![
                ("Content-Type", "application/json".to_string()),
                ("Access-Control-Expose-Headers", "Mcp-Session-Id".to_string()),
            ];
            if let Some(o) = origin {
                headers.push(("Access-Control-Allow-Origin", o));
            }
            if let Some(name) = new_session {
                let id = super::settings::new_token();
                shared.lock().unwrap().clients.insert(id.clone(), ClientInfo { name, last_seen: Instant::now() });
                headers.push(("Mcp-Session-Id", id));
            }
            if responses.is_empty() {
                return respond(out, "202 Accepted", &[], b"");
            }
            let body = if batch { J::Array(responses).to_string() } else { responses.swap_remove(0).to_string() };
            respond(out, "200 OK", &headers, body.as_bytes())
        }
        _ => respond(out, "405 Method Not Allowed", &[("Allow", "POST, DELETE".into())], b""),
    }
}

fn call_editor(tx: &Sender<Job>, shared: &Arc<Mutex<Shared>>, tool: &str, args: J, client: &str, key: &str) -> ToolResult {
    #[cfg(target_os = "android")]
    let background = crate::android::lifecycle::is_backgrounded();
    #[cfg(not(target_os = "android"))]
    let background = false;
    if let Ok(mut s) = shared.lock() {
        s.bg.calls += 1;
        s.bg.last_call = Some(Instant::now());
    }
    // A few tools read state the panel keeps current, so they answer here
    // instead of waiting for a frame the background does not have.
    // tunnel_status has no editor-side implementation, so it answers here in
    // the foreground too.
    if background || tool == "tunnel_status" {
        if let Some(r) = background_tool(shared, tool, &args, key, background) {
            super::audit::record("background", None, client, tool, Some(&args), Some(!r.is_error), Some(&r.summary()), Some("answered while the app was in the background"));
            return r;
        }
    }
    let (reply, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    if tx.send(Job { tool: tool.to_string(), args, client: client.to_string(), key: key.to_string(), reply, cancel: cancel.clone() }).is_err() {
        return ToolResult::error("rustudio's MCP server stopped");
    }
    #[cfg(target_os = "android")]
    if background {
        // The loop is blocked in the activity's looper while it is paused:
        // wake it, so it runs the frame that carries this call.
        crate::android::wake_loop();
    }
    if let Some(ctx) = shared.lock().unwrap().ctx.clone() {
        ctx.request_repaint();
    }
    let wait = if background { BG_CALL_TIMEOUT } else { CALL_TIMEOUT };
    match rx.recv_timeout(wait) {
        Ok(r) => r,
        Err(_) if background => {
            cancel.store(true, Ordering::Relaxed);
            background_refusal(shared, tool)
        }
        Err(_) => {
            cancel.store(true, Ordering::Relaxed);
            ToolResult::error("rustudio didn't answer the call (the window closed, or its frame loop is stuck)")
        }
    }
}

/// The tools that answer without the editor's frame: they read the state the
/// panel keeps up to date, so they still work with the app in the background.
fn background_tool(shared: &Arc<Mutex<Shared>>, tool: &str, args: &J, key: &str, background: bool) -> Option<ToolResult> {
    // A snapshot, so a network call below never holds the lock the editor's
    // frame needs.
    let bg = {
        let s = shared.lock().ok()?;
        s.bg.clone()
    };
    // Not the snapshot: the panel stops running frames in the background, so
    // the flag from the last frame would keep saying "foreground".
    let foreground = !background;
    let secs = |t: Option<Instant>| t.map(|t| t.elapsed().as_secs());
    // The same group gate a foreground call gets: the window's switches, and
    // the link's own permissions.
    if matches!(tool, "tunnel_status" | "read_errors" | "read_output" | "get_tree" | "get_source" | "get_properties" | "grep_scripts" | "asset_info" | "cloud_list_experiences" | "cloud_list_places" | "cloud_versions" | "upload_asset" | "queue_write" | "activity_log" | "save_to_roblox" | "publish_to_roblox" | "diagnose") {
        if let Some(def) = super::tools::find(tool) {
            let g = def.group;
            let open = bg.groups.contains(&g.key());
            let allowed = open
                && (key == "master"
                    || bg
                        .key_groups
                        .iter()
                        .find(|(id, _)| id == key)
                        .is_some_and(|(_, gs)| gs.contains(&g.key())));
            if !allowed {
                return Some(ToolResult::error(if open {
                    format!("This agent link is not allowed the \"{}\" tool group (it was made with narrower permissions). Ask the person for a link with that permission, or to change it in the MCP panel.", g.label())
                } else {
                    format!("The \"{}\" tool group is off in this rustudio window (top bar > MCP > Allowed tools).", g.label())
                }));
            }
        }
    }
    match tool {
        "diagnose" => return Some(super::diagnose::background(&bg, super::diagnose::account_check(cloud_api()))),
        "save_to_roblox" | "publish_to_roblox" => {
            let (r, note) = super::bgsave::run(&bg, cloud_api(), tool, args);
            if let (Some(n), Ok(mut s)) = (note, shared.lock()) {
                s.saved.push(n);
            }
            return Some(r);
        }
        "activity_log" => return Some(super::audit::read(args)),
        // Queued here, not in the editor: the editor runs no frames in the
        // background, so there is nothing to dispatch to.
        "queue_write" => {
            let inner = args.get("tool").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let targs = args.get("args").cloned().unwrap_or_else(|| json!({}));
            if let Err(why) = super::queue::check(&inner).map(|_| ()).and_then(|_| super::audit::protect(&targs)) {
                return Some(ToolResult::error(why));
            }
            let Ok(mut s) = shared.lock() else {
                return Some(ToolResult::error("rustudio is shutting down"));
            };
            if s.inbox.len() >= 100 {
                return Some(ToolResult::error(format!(
                    "The queue already holds {} writes. Wait until rustudio drains them before queueing more.",
                    s.inbox.len()
                )));
            }
            s.inbox.push(super::queue::Queued {
                id: 0,
                tool: inner.clone(),
                args: targs,
                at: super::settings::unix_now(),
                state: "waiting".into(),
                result: None,
                error: None,
            });
            let n = s.inbox.len();
            return Some(ToolResult::json(&json!({
                "queued": true,
                "tool": inner,
                "waiting": n,
                "note": "It runs the moment rustudio is back in front, in order, starting from a checkpoint. write_queue shows what happened to each entry.",
            })));
        }
        "tunnel_status" => {
            let refused: Vec<J> = bg
                .refused
                .iter()
                .rev()
                .take(20)
                .map(|(t, at)| json!({ "tool": t, "seconds_ago": at.elapsed().as_secs() }))
                .collect();
            Some(ToolResult::json(&json!({
                "uptime_seconds": secs(bg.started),
                "link": &bg.link,
                "permanent_link": &bg.permanent_link,
                "tunnel_running": bg.tunnel_running,
                "tunnel_error": &bg.tunnel_error,
                "relay_registered": bg.relay_registered,
                "relay_error": &bg.relay_error,
                "last_self_check_seconds_ago": secs(bg.last_check_at),
                "last_self_check_ok": bg.last_check_ok,
                "app_in_foreground": foreground,
                "calls": bg.calls,
                "last_call_seconds_ago": secs(bg.last_call),
                "refused_while_backgrounded": refused,
                "heartbeat": super::heartbeat::status(),
                "tools_that_work_while_backgrounded": ["tunnel_status", "read_errors", "read_output", "get_tree", "get_source", "get_properties", "grep_scripts", "asset_info", "cloud_list_experiences", "cloud_list_places", "cloud_versions", "upload_asset (apply_to is queued)", "save_to_roblox", "publish_to_roblox (only when the copy is current)", "activity_log", "queue_write"],
                "note": if foreground {
                    "rustudio is in the foreground: every tool runs."
                } else {
                    "rustudio is in the background. This answer came from the link's own state; a tool that needs the editor's window waits for the app to come back, and the ones refused meanwhile are listed above."
                },
            })))
        }
        "read_errors" => {
            let warn = args.get("include_warnings").and_then(|v| v.as_bool()).unwrap_or(false);
            let limit = args.get("limit").and_then(|v| v.as_u64()).map_or(50, |l| l.clamp(1, 500)) as usize;
            let src = if warn { &bg.errors_with_warnings } else { &bg.errors };
            let mut list: Vec<J> = src.clone();
            let cut = list.len().saturating_sub(limit);
            list.drain(..cut);
            Some(ToolResult::json(&json!({
                "errors": list,
                "next": bg.errors_next,
                "background": background,
                "snapshot_seconds_ago": secs(bg.errors_at),
                "note": if foreground {
                    "Live from the Output panel."
                } else {
                    "The app is in the background: this is the last snapshot the editor took of the Output panel, so `since` is ignored here and nothing newer appears until the app comes back."
                },
            })))
        }
        "cloud_list_experiences" => Some(match cloud_api() {
            Err(e) => ToolResult::error(e),
            Ok(api) => match api.my_experiences() {
                Ok(list) => ToolResult::json(&json!({ "background": background, "experiences": list.iter().map(|e| json!({
                    "universe_id": e.id, "name": e.name, "root_place_id": e.root_place_id,
                    "creator": e.creator_name, "creator_id": e.creator_id, "updated": e.updated, "team_create": e.team_create })).collect::<Vec<_>>() })),
                Err(e) => ToolResult::error(e.0),
            },
        }),
        "cloud_list_places" => {
            let u = args.get("universe_id").and_then(|v| v.as_u64()).filter(|v| *v > 0);
            Some(match (cloud_api(), u) {
                (Err(e), _) => ToolResult::error(e),
                (_, None) => ToolResult::error("universe_id: a positive integer"),
                (Ok(api), Some(u)) => match api.places(u) {
                    Ok(p) => ToolResult::json(&json!({ "background": background, "universe_id": u, "places": p.iter().map(|p| json!({ "place_id": p.id, "name": p.name, "description": p.description })).collect::<Vec<_>>() })),
                    Err(e) => ToolResult::error(e.0),
                },
            })
        }
        "cloud_versions" => {
            let p = args.get("place_id").and_then(|v| v.as_u64()).filter(|v| *v > 0);
            Some(match (cloud_api(), p) {
                (Err(e), _) => ToolResult::error(e),
                (_, None) => ToolResult::error("place_id: a positive integer"),
                (Ok(api), Some(p)) => match api.versions(p) {
                    Ok(v) => ToolResult::json(&json!({ "background": background, "place_id": p, "versions": v.iter().map(|v| json!({ "version": v.version, "created": v.created, "published": v.published, "kind": v.kind })).collect::<Vec<_>>() })),
                    Err(e) => ToolResult::error(e.0),
                },
            })
        }
        "upload_asset" => {
            // apply_to: checked against the warm copy now, the upload happens now,
            // and the property is set when the editor runs again (queued).
            let apply: Option<(String, String)> = match args.get("apply_to").and_then(|v| v.as_str()) {
                None => None,
                Some(path) => {
                    let Some(sn) = bg.snap.clone() else {
                        return Some(ToolResult::error("apply_to: rustudio has no copy of the place yet, so the instance cannot be checked. Nothing was uploaded."));
                    };
                    let r = match super::tree::resolve(&sn.doc, path) {
                        Ok(r) => r,
                        Err(e) => return Some(ToolResult::error(format!("apply_to: {e}. Nothing was uploaded."))),
                    };
                    let class = sn.doc.class_of(r).map(|c| c.to_string()).unwrap_or_default();
                    let prop = match args.get("property").and_then(|v| v.as_str()) {
                        Some(p) => p.to_string(),
                        None => match super::assets::asset_property(&class) {
                            Some(p) => p.to_string(),
                            None => return Some(ToolResult::error(format!("apply_to: {class} has no obvious asset property: pass property. Nothing was uploaded."))),
                        },
                    };
                    Some((path.to_string(), prop))
                }
            };
            if bg.ask_writes {
                return Some(ToolResult::error("This rustudio window asks the person before writes, and nobody can answer that while the app is in the background. Nothing was uploaded. Wait until rustudio is in front, or ask the person to change the confirmation setting in the MCP panel."));
            }
            Some(match super::assets::upload_request(args) {
                Err(e) => ToolResult::error(e),
                Ok(req) => match cloud_api() {
                    Err(e) => ToolResult::error(e),
                    Ok(api) => match super::assets::upload_with(&api, &req) {
                        Ok(mut v) => {
                            if let Some((path, prop)) = apply {
                                let url = v.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
                                let mut props = serde_json::Map::new();
                                props.insert(prop.clone(), json!(url));
                                let qargs = json!({ "path": path, "properties": props });
                                if let Ok(mut s) = shared.lock() {
                                    s.inbox.push(super::queue::Queued { id: 0, tool: "set_properties".into(), args: qargs, at: super::settings::unix_now(), state: "waiting".into(), result: None, error: None });
                                }
                                v["apply_queued"] = json!({ "path": path, "property": prop, "value": url, "note": "Uploaded now. Setting it on the instance is queued and happens the moment rustudio is back in front (write_queue shows it)." });
                            }
                            ToolResult::json(&v)
                        }
                        Err(e) => ToolResult::error(e),
                    },
                },
            })
        }
        "get_tree" => match bg.snap.clone() {
            None => Some(ToolResult::error("rustudio has not taken a snapshot of the place yet, so the tree cannot be read while the app is in the background. Bring it to the front for a moment and call again.")),
            Some(sn) => Some(match sn.get_tree(args) {
                Ok(mut v) => {
                    v["snapshot"] = sn.stamp(bg.live_revision);
                    ToolResult::json(&v)
                }
                Err(e) => ToolResult::error(e),
            }),
        },
        "get_source" => match bg.snap.clone() {
            None => Some(ToolResult::error("rustudio has not taken a snapshot of the place yet, so a script cannot be read while the app is in the background. Bring it to the front for a moment and call again.")),
            Some(sn) => Some(match sn.get_source(args) {
                Ok(text) => {
                    let behind = if bg.live_revision == sn.revision { String::new() } else { " (a change landed after it)".to_string() };
                    ToolResult::text(format!("-- snapshot: {}s old, revision {}{}\n{text}", sn.at.elapsed().as_secs(), sn.revision, behind))
                }
                Err(e) => ToolResult::error(e),
            }),
        },
        "grep_scripts" => match bg.snap.clone() {
            None => Some(ToolResult::error("rustudio has not taken a snapshot of the place yet, so scripts cannot be searched while the app is in the background. Bring it to the front for a moment and call again.")),
            Some(sn) => Some(match sn.grep_scripts(args) {
                Ok(text) => ToolResult::text(format!("-- snapshot: {}s old, revision {}\n{text}", sn.at.elapsed().as_secs(), sn.revision)),
                Err(e) => ToolResult::error(e),
            }),
        },
        "asset_info" => match bg.snap.clone() {
            None => Some(ToolResult::error("rustudio has not taken a snapshot of the place yet, so a property cannot be read while the app is in the background. Bring it to the front for a moment and call again.")),
            Some(sn) => Some(match sn.asset_info(args) {
                Ok(mut v) => {
                    v["snapshot"] = sn.stamp(bg.live_revision);
                    ToolResult::json(&v)
                }
                Err(e) => ToolResult::error(e),
            }),
        },
        "read_output" => {
            let limit = args.get("limit").and_then(|v| v.as_f64()).map_or(200, |l| l.clamp(1.0, 5000.0) as usize);
            let levels: Option<Vec<String>> = args.get("levels").and_then(|l| l.as_array()).map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_lowercase)).collect());
            let contains = args.get("contains").and_then(|v| v.as_str()).map(str::to_lowercase);
            let since = args.get("since").and_then(|v| v.as_u64());
            let first = bg.out.first().map_or(bg.out_next, |l| l.0);
            let pick = |l: &&(u64, String, &'static str, String)| {
                levels.as_ref().is_none_or(|lv| lv.iter().any(|x| x == l.2)) && contains.as_ref().is_none_or(|c| l.3.to_lowercase().contains(c))
            };
            let lines: Vec<&(u64, String, &'static str, String)> = match since {
                Some(seq) => bg.out.iter().filter(|l| l.0 >= seq).filter(pick).take(limit).collect(),
                None => {
                    let all: Vec<&(u64, String, &'static str, String)> = bg.out.iter().filter(pick).collect();
                    all[all.len().saturating_sub(limit)..].to_vec()
                }
            };
            let next = match (since, lines.last()) {
                (Some(_), Some(l)) if lines.len() == limit => l.0 + 1,
                _ => bg.out_next,
            };
            Some(ToolResult::json(&json!({
                "lines": lines.iter().map(|l| json!({ "seq": l.0, "at": l.1, "level": l.2, "text": l.3 })).collect::<Vec<_>>(),
                "next": next,
                "dropped": since.is_some_and(|s| s < first),
                "snapshot": { "age_seconds": secs(bg.out_at), "complete": foreground },
            })))
        }
        "get_properties" => match bg.snap.clone() {
            None => Some(ToolResult::error("rustudio has not taken a snapshot of the place yet, so properties cannot be read while the app is in the background. Bring it to the front for a moment and call again.")),
            Some(sn) => Some(match sn.get_properties(args) {
                Ok(mut v) => {
                    v["snapshot"] = sn.stamp(bg.live_revision);
                    ToolResult::json(&v)
                }
                Err(e) => ToolResult::error(e),
            }),
        },
        _ => None,
    }
}

/// A Cloud API for the signed-in account, usable from a thread that is not
/// the editor's: `downloader()` shares the cookie, so a rotation still
/// reaches every copy.
fn cloud_api() -> Result<rustudio_account::CloudApi, String> {
    const SIGNED_OUT: &str = "Nobody is signed in to Roblox in rustudio, so nothing can reach the account. Nothing was changed: the person has to sign in in the app first.";
    let shared = rustudio_core::assets::session_client().ok_or(SIGNED_OUT)?;
    let guard = shared.lock().map_err(|_| "rustudio's account state is busy; try again".to_string())?;
    let client = guard.as_ref().ok_or(SIGNED_OUT)?;
    Ok(rustudio_account::CloudApi::new(client.session.downloader(), Default::default(), None))
}

/// Why a call could not run with the app in the background: names the tool,
/// what the background is missing, and what does work there.
fn background_refusal(shared: &Arc<Mutex<Shared>>, tool: &str) -> ToolResult {
    if let Ok(mut s) = shared.lock() {
        s.bg.refused.push((tool.to_string(), Instant::now()));
        let cut = s.bg.refused.len().saturating_sub(50);
        s.bg.refused.drain(..cut);
    }
    ToolResult::error(format!(
        "Nothing ran: `{tool}` needs rustudio's editor window, and Android tears that window down when another app comes forward, so the call never reached the place. No change was made. Still working while rustudio is in the background: tunnel_status, read_errors, the reads (get_tree, get_source, get_properties, grep_scripts, asset_info, read_output) from a snapshot the editor keeps, with its age in every answer, the Roblox account reads (cloud_list_experiences, cloud_list_places, cloud_versions) and upload_asset without apply_to. Bring rustudio back to the front and call again; tunnel_status lists what was refused in the meantime."
    ))
}

pub struct Reply {
    pub response: Option<J>,
    /// An `initialize`: the client's name, for a new session.
    pub initialized: Option<String>,
}

/// One JSON-RPC message: initialize, ping, tools/list, tools/call (through
/// `call`), notifications.
pub fn handle_message(msg: &J, info: &J, call: &mut dyn FnMut(&str, J) -> ToolResult) -> Reply {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let ok = |result: J| Reply { response: Some(json!({ "jsonrpc": "2.0", "id": id.clone(), "result": result })), initialized: None };
    let err = |code: i64, message: String| Reply {
        response: Some(json!({ "jsonrpc": "2.0", "id": id.clone(), "error": { "code": code, "message": message } })),
        initialized: None,
    };
    // A response or a notification: nothing to answer.
    if id.is_none() || method.is_empty() {
        return Reply { response: None, initialized: None };
    }
    let params = msg.get("params").cloned().unwrap_or(J::Null);
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or(PROTOCOL_VERSIONS[0]);
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(PROTOCOL_VERSIONS[0]);
            let client = params
                .pointer("/clientInfo/name")
                .and_then(|n| n.as_str())
                .map(|n| match params.pointer("/clientInfo/version").and_then(|v| v.as_str()) {
                    Some(v) => format!("{n} {v}"),
                    None => n.to_string(),
                })
                .unwrap_or_else(|| "client".into());
            let mut r = ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false }, "resources": { "listChanged": false, "subscribe": false }, "prompts": { "listChanged": false } },
                "serverInfo": { "name": "rustudio", "title": "RuStudio", "version": env!("CARGO_PKG_VERSION") },
                "instructions": instructions(info),
            }));
            r.initialized = Some(client);
            r
        }
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({ "tools": super::tools::list() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(|n| n.as_str()) else {
                return err(-32602, "tools/call needs a name".into());
            };
            if super::tools::find(name).is_none() {
                return err(-32602, format!("Unknown tool: {name}"));
            }
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let r = call(name, args);
            // Machine-readable alongside the text: an agent can branch on
            // code without parsing prose, and knows whether to retry.
            let mut structured = json!({ "ok": !r.is_error, "tool": name });
            if r.is_error {
                let msg = r.summary();
                let (code, retryable, hint) = error_code(&msg);
                structured["error"] = json!({ "code": code, "message": msg, "retryable": retryable, "hint": hint });
            }
            ok(json!({ "content": r.content, "isError": r.is_error, "structuredContent": structured }))
        }
        "resources/list" => ok(json!({ "resources": resources() })),
        "resources/read" => {
            let uri = params.get("uri").and_then(|u| u.as_str()).unwrap_or("");
            let Some((tool, args)) = resource_call(uri) else {
                return err(-32602, format!("Unknown resource: {uri}"));
            };
            let r = call(tool, args);
            if r.is_error {
                return err(-32603, r.summary());
            }
            ok(json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": r.summary() }] }))
        }
        "prompts/list" => ok(json!({ "prompts": prompts() })),
        "prompts/get" => {
            let Some(name) = params.get("name").and_then(|n| n.as_str()) else {
                return err(-32602, "prompts/get needs a name".into());
            };
            match prompt_text(name, params.get("arguments")) {
                Some((desc, text)) => ok(json!({
                    "description": desc,
                    "messages": [{ "role": "user", "content": { "type": "text", "text": text } }],
                })),
                None => err(-32602, format!("Unknown prompt: {name}")),
            }
        }
        _ => err(-32601, format!("Method not found: {method}")),
    }
}

/// The read-only handles an agent can list and fetch without a tool call.
fn resources() -> Vec<J> {
    vec![
        json!({ "uri": "rustudio://session", "name": "Session", "mimeType": "application/json",
                "description": "This window: the open place, mode (edit / play / run), unsaved changes, the other windows, tool groups on." }),
        json!({ "uri": "rustudio://place/tree", "name": "Place tree", "mimeType": "application/json",
                "description": "The instance tree three levels down from game: path, class, id, child count." }),
        json!({ "uri": "rustudio://place/scripts", "name": "Scripts", "mimeType": "application/json",
                "description": "Every script in the place with its path and class." }),
        json!({ "uri": "rustudio://output", "name": "Output", "mimeType": "application/json",
                "description": "The last 200 Output lines with their sequence numbers." }),
        json!({ "uri": "rustudio://output/errors", "name": "Errors", "mimeType": "application/json",
                "description": "Script errors with script path, line and stack." }),
    ]
}

/// A resource read is a read-only tool call, so there is one implementation.
fn resource_call(uri: &str) -> Option<(&'static str, J)> {
    Some(match uri {
        "rustudio://session" => ("session_info", json!({})),
        "rustudio://place/tree" => ("get_tree", json!({ "path": "game", "depth": 3 })),
        "rustudio://place/scripts" => ("get_tree", json!({ "path": "game", "class": "LuaSourceContainer" })),
        "rustudio://output" => ("read_output", json!({ "limit": 200 })),
        "rustudio://output/errors" => ("read_errors", json!({})),
        _ => return None,
    })
}

/// Starting points an agent can ask the server for.
fn prompts() -> Vec<J> {
    vec![
        json!({ "name": "build_game", "title": "Build a game",
                "description": "How to build something in this place end to end without guessing: inspect, checkpoint, build, playtest, read the errors, fix, then save.",
                "arguments": [{ "name": "goal", "description": "What to build, in the person's words", "required": true }] }),
        json!({ "name": "fix_errors", "title": "Fix the current errors",
                "description": "Read every script error with its script, line and stack, fix the cause, and prove it with a playtest.",
                "arguments": [] }),
        json!({ "name": "save_place", "title": "Save or publish to Roblox",
                "description": "Save the open place to the person's Roblox account, or publish it, and report the version or the real error.",
                "arguments": [{ "name": "universe_id", "description": "Which experience, when there are several", "required": false }] }),
    ]
}

fn prompt_text(name: &str, args: Option<&J>) -> Option<(&'static str, String)> {
    let arg = |k: &str| args.and_then(|a| a.get(k)).and_then(|v| v.as_str()).unwrap_or("").to_string();
    Some(match name {
        "build_game" => {
            let goal = arg("goal");
            let goal = if goal.is_empty() { "the person's request".to_string() } else { goal };
            ("Build a game end to end", format!(
                "You are driving an open RuStudio window through its MCP tools. Build: {goal}.\n\n\
                 Work in this order and do not guess paths:\n\
                 1. session_info: which place is open and what mode it is in.\n\
                 2. checkpoint with a label: so every step you are about to take can be undone in one call.\n\
                 3. get_tree to see what is already there; get_properties and get_source to read what matters.\n\
                 4. Build with create_instance, set_properties and set_source. Scripts get real Luau; never leave a stub.\n\
                 5. playtest: it runs the place, stops it, and returns every script error with script, line and stack.\n\
                 6. Fix what it reports with get_source plus set_source, then playtest again. Repeat until error_count is 0.\n\
                 7. Only then save or publish (save_to_roblox / publish_to_roblox, account group on, the person confirms once).\n\n\
                 If a tool is refused because a group is off, say which group in words the person can act on. \
                 Do not call a write tool in a loop hoping it works."
            ))
        }
        "fix_errors" => ("Fix the current errors", "Call read_errors. Each error comes with the script path, the line, the message and the stack frames. For each one: get_source around that line, work out the cause, fix it with set_source, then playtest. Repeat until read_errors returns no errors, then report what was wrong in one line each. If the fix needs to know the place structure, get_tree first.".to_string()),
        "save_place" => {
            let u = arg("universe_id");
            let which = if u.is_empty() { String::new() } else { format!(" universe_id={u}") };
            ("Save or publish the place", format!("Save the open place to the person's Roblox account with save_to_roblox{which}. It waits for Roblox and returns the place id, universe id and the new version, or the real error (signed out, a version conflict). Use publish_to_roblox when the intent is to publish. The account tool group has to be on, and the first write asks the person in the app. Report the version you got, or the exact error, and never claim a save that did not return a version."))
        }
        _ => return None,
    })
}

/// What kind of failure an error text is, for a client that branches on it.
fn error_code(msg: &str) -> (&'static str, bool, &'static str) {
    let m = msg.to_lowercase();
    let has = |s: &str| m.contains(s);
    if has("tool group is off") || has("not allowed the") {
        ("group_off", false, "The person turns tool groups on in the app: top bar > MCP > Allowed tools. Ask for that group, or do it a different way.")
    } else if has("background") {
        ("app_backgrounded", true, "Ask the person to bring rustudio to the foreground, then retry the same call.")
    } else if has("play is starting or running") || has("play isn't running") {
        ("busy", true, "Call stop first, or target the running game with run_luau target \"server\" / \"client\".")
    } else if has("not signed in") {
        ("signed_out", false, "The person signs in once in the app: top bar > Account.")
    } else if has("unknown tool") {
        ("unknown_tool", false, "tools/list has the exact names.")
    } else if has("timed out") || has("didn't come back") || has("didn't start in") || has("didn't stop in") {
        ("timeout", true, "The operation may still be running: check with session_info or read_output before retrying.")
    } else if has("waiting for the person") || has("needs the person") {
        ("needs_confirmation", true, "The person has to tap allow in the app; the call is waiting for them.")
    } else {
        ("failed", true, "Read the message: it names what was wrong and what to change.")
    }
}

fn instructions(info: &J) -> String {
    let place = info.get("title").and_then(|t| t.as_str()).unwrap_or("?");
    format!(
        "This is one open RuStudio window (pid {}, \"{place}\"): a native Roblox Studio. Tools act on it live: \
         the Explorer tree, properties, scripts and Luau in the edit DataModel, Play / Run and their DataModels, Output, \
         screenshots, and a live Team Create session when one is open. Paths are GetFullName paths (\"Workspace.Map.Door\"). \
         Writes are undoable (undo). On a live Team Create place, writes reach every collaborator and script edits become \
         drafts to commit (team_create_commit_drafts), then team_create_wait. Tool groups the person turned off fail with a \
         message saying so. For RuANIMATOR animations, ALWAYS use anim_inspect_rig -> anim_create -> anim_playback with local joint Euler angles (rot_deg) + optional local offset (pos), never world-space CFrames via create_instance. session_info lists the other rustudio windows.",
        info.get("pid").and_then(|p| p.as_u64()).unwrap_or(0)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(msg: J) -> Reply {
        let mut calls = Vec::new();
        let mut call = |tool: &str, args: J| {
            calls.push((tool.to_string(), args.clone()));
            ToolResult::text(format!("{tool} {args}"))
        };
        handle_message(&msg, &json!({ "pid": 1, "title": "Place1" }), &mut call)
    }

    #[test]
    fn initialize_lists_and_calls() {
        let r = rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26", "clientInfo": { "name": "claude-code", "version": "2.0" } } }));
        let res = r.response.unwrap();
        assert_eq!(res["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(res["result"]["serverInfo"]["name"], "rustudio");
        assert_eq!(r.initialized.as_deref(), Some("claude-code 2.0"));
        // An unknown version gets the newest.
        let r = rpc(json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "1999-01-01" } }));
        assert_eq!(r.response.unwrap()["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
        let r = rpc(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        assert!(r.response.is_none());
        let list = rpc(json!({ "jsonrpc": "2.0", "id": "a", "method": "tools/list" })).response.unwrap();
        assert!(list["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "run_luau"));
        let call = rpc(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "get_tree", "arguments": { "path": "Workspace" } } })).response.unwrap();
        assert_eq!(call["id"], 3);
        assert_eq!(call["result"]["isError"], false);
        assert!(call["result"]["content"][0]["text"].as_str().unwrap().starts_with("get_tree"));
        let bad = rpc(json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "nope" } })).response.unwrap();
        assert_eq!(bad["error"]["code"], -32602);
        let unknown = rpc(json!({ "jsonrpc": "2.0", "id": 5, "method": "sampling/whatever" })).response.unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
    }

    #[test]
    fn origins_and_tokens() {
        assert!(origin_allowed(None));
        assert!(origin_allowed(Some("http://localhost:3000")));
        assert!(origin_allowed(Some("http://127.0.0.1")));
        assert!(origin_allowed(Some("http://[::1]:8080")));
        assert!(!origin_allowed(Some("https://evil.example")));
        assert!(!origin_allowed(Some("http://localhost.evil.example")));
        assert!(token_ok(Some("Bearer abc123"), "abc123"));
        assert!(!token_ok(Some("Bearer abc124"), "abc123"));
        assert!(!token_ok(Some("Bearer abc"), "abc123"));
        assert!(!token_ok(None, "abc123"));
    }

    #[test]
    fn endpoint_paths() {
        assert_eq!(endpoint("/mcp"), Some(None));
        assert_eq!(endpoint("/"), Some(None));
        assert_eq!(endpoint("/mcp/abc"), Some(Some("abc")));
        assert_eq!(endpoint("/mcp/"), None);
        assert_eq!(endpoint("/mcp/abc/def"), None);
        assert_eq!(endpoint("/.well-known/oauth-protected-resource"), None);
    }

    #[test]
    fn http_round_trip_with_token() {
        let shared = Arc::new(Mutex::new(Shared { token: "t0k".into(), require_token: true, ..Default::default() }));
        let mut server = Server::start(47100, 50, shared.clone()).unwrap();
        let port = server.port;
        // Answer calls from a stand-in UI thread.
        let jobs = std::mem::replace(&mut server.jobs, channel().1);
        std::thread::spawn(move || {
            while let Ok(job) = jobs.recv() {
                let _ = job.reply.send(ToolResult::text(format!("ran {}", job.tool)));
            }
        });
        let post = |auth: Option<&str>, body: &str| -> (String, String) {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let auth = auth.map(|a| format!("Authorization: Bearer {a}\r\n")).unwrap_or_default();
            write!(s, "POST /mcp HTTP/1.1\r\nHost: x\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            let mut text = String::new();
            s.read_to_string(&mut text).unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            (head.to_string(), body.to_string())
        };
        let (head, _) = post(None, "{}");
        assert!(head.starts_with("HTTP/1.1 401"), "{head}");
        let (head, body) = post(Some("t0k"), r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"test"}}}"#);
        assert!(head.starts_with("HTTP/1.1 200") && head.contains("Mcp-Session-Id"), "{head}");
        assert!(body.contains("rustudio"));
        assert_eq!(shared.lock().unwrap().connected().len(), 1);
        let (_, body) = post(Some("t0k"), r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_info"}}"#);
        assert!(body.contains("ran session_info"), "{body}");
        let (head, _) = post(Some("t0k"), r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        assert!(head.starts_with("HTTP/1.1 202"), "{head}");
    }
}
