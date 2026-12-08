//! Errors an agent can see: a feed of script errors with script path, line
//! and stack, a wait for the next error or matching line (no blind polling),
//! and a one-call playtest that runs Play for N seconds and reports what went
//! wrong.

use std::time::{Duration, Instant};

use rustudio_engine::runtime::STACK_MARK;
use serde_json::{json, Value as J};

use super::server::ToolResult;
use super::settings::Group;
use super::tools::ToolDef;
use super::{OutLine, Step};
use crate::app::Editor;

type R<T> = Result<T, String>;

pub static TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "read_errors",
        group: Group::Read,
        write: false,
        doc_write: false,
        description: "Script errors (and optionally warnings) from the Output since a cursor, each with the message, the script path and line it came from, and the stack frames (script, line, function). Works for edit-mode Luau, Play server and Play client. Pass the returned `next` back as `since` to read only new ones.",
        props: r#"{"since": {"type": "integer", "minimum": 0, "description": "Cursor from a previous call (default: the last 20 errors)"}, "include_warnings": {"type": "boolean"}, "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Default 50"}}"#,
        required: &[],
    },
    ToolDef {
        name: "wait_for_output",
        group: Group::Read,
        write: false,
        doc_write: false,
        description: "Waits until the Output gets a new error (errors_only:true), or a new line containing `contains`, or the timeout, and returns what arrived with its script/line/stack. Use it instead of polling read_output: for example start play, then wait_for_output with errors_only to learn about the first runtime error as it happens. `since` defaults to now; pass an earlier cursor to also catch lines already printed.",
        props: r#"{"contains": {"type": "string", "description": "Case-insensitive substring a line must contain"}, "errors_only": {"type": "boolean", "description": "Return on the next error line"}, "include_warnings": {"type": "boolean", "description": "With errors_only, warnings count too"}, "since": {"type": "integer", "minimum": 0}, "timeout": {"type": "number", "minimum": 0.5, "maximum": 300, "description": "Seconds, default 30"}}"#,
        required: &[],
    },
    ToolDef {
        name: "playtest",
        group: Group::Play,
        write: true,
        doc_write: false,
        description: "Runs a test session end to end: starts Play (or Run), lets it run `seconds`, stops it, and returns every script error with script path, line and stack, the warnings, the last Output lines and how long it ran. ok is false when any error was raised. Use it as the check after every change. With stop_on_error (default true) it stops as soon as the first error appears.",
        props: r#"{"mode": {"enum": ["play", "run"]}, "seconds": {"type": "number", "minimum": 1, "maximum": 300, "description": "Default 10"}, "stop_on_error": {"type": "boolean"}}"#,
        required: &[],
    },
];

pub(crate) enum PlayPhase {
    Starting,
    Running { since: Instant },
    Stopping,
}

/// "Script 'Full.Name', Line 12 - function foo" -> (script, line, function).
fn frame(text: &str) -> Option<J> {
    let t = text.trim_start_matches(STACK_MARK);
    let rest = t.strip_prefix("Script '")?;
    let (script, rest) = rest.split_once("', Line ")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let line: u32 = digits.parse().ok()?;
    let func = rest.split(" - function ").nth(1).map(|f| f.split("  \u{2014}  ").next().unwrap_or(f).to_string());
    Some(json!({ "script": script, "line": line, "function": func }))
}

/// Groups an Output slice into entries: each error/warn line with its stack.
pub(crate) fn entries<'a>(lines: impl Iterator<Item = &'a OutLine>, warnings: bool) -> Vec<J> {
    let mut out: Vec<J> = Vec::new();
    let mut open: Option<usize> = None;
    for l in lines {
        let stackish = l.text.starts_with(STACK_MARK);
        if stackish {
            if let Some(i) = open {
                if let Some(f) = frame(&l.text) {
                    out[i]["stack"].as_array_mut().map(|a| a.push(f));
                }
            }
            continue;
        }
        open = None;
        if l.kind == "error" || (warnings && l.kind == "warn") {
            let origin = rustudio_engine::runtime::error_origin(&l.text).map(|(p, n)| (p.to_string(), n));
            out.push(json!({
                "seq": l.seq, "at": l.at, "level": l.kind, "message": l.text,
                "script": origin.as_ref().map(|o| o.0.clone()), "line": origin.as_ref().map(|o| o.1),
                "stack": [],
            }));
            open = Some(out.len() - 1);
        }
    }
    // An error with no explicit "Name:line" prefix takes its first frame.
    for e in out.iter_mut() {
        if e["script"].is_null() {
            if let Some(f) = e["stack"].as_array().and_then(|a| a.first()).cloned() {
                e["script"] = f["script"].clone();
                e["line"] = f["line"].clone();
            }
        }
    }
    out
}

impl Editor {
    pub(crate) fn mcp_errors_call(&mut self, tool: &str, a: &J) -> R<Step> {
        let num = |k: &str| a.get(k).and_then(|v| v.as_f64());
        let flag = |k: &str, d: bool| a.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
        match tool {
            "read_errors" => {
                let out = &self.mcp.output;
                let warn = flag("include_warnings", false);
                let limit = num("limit").map_or(50, |l| l.clamp(1.0, 500.0) as usize);
                let since = a.get("since").and_then(|v| v.as_u64());
                let mut list = entries(out.lines.iter().filter(|l| since.is_none_or(|s| l.seq >= s)), warn);
                if since.is_none() {
                    let n = list.len().saturating_sub(20);
                    list.drain(..n);
                }
                list.truncate(limit);
                Ok(ToolResult::json(&json!({ "errors": list, "next": out.next, "playing": self.mcp_mode() })).into())
            }
            "wait_for_output" => {
                let since = a.get("since").and_then(|v| v.as_u64()).unwrap_or(self.mcp.output.next);
                let timeout = Duration::from_secs_f64(num("timeout").unwrap_or(30.0).clamp(0.5, 300.0));
                Ok(Step::Wait(
                    super::Op::OutWait {
                        since,
                        contains: a.get("contains").and_then(|v| v.as_str()).map(str::to_lowercase),
                        errors_only: flag("errors_only", false),
                        warnings: flag("include_warnings", false),
                    },
                    timeout,
                ))
            }
            "playtest" => {
                use crate::studio_ui::RunType;
                if self.game.play.is_some() || self.game.is_starting_play() {
                    return Err(format!("Already running or starting ({}); call stop first", self.mcp_mode()));
                }
                if self.place_loading() {
                    return Err("A place is still loading; try again when it has opened.".into());
                }
                let t = match a.get("mode").and_then(|v| v.as_str()).unwrap_or("play") {
                    "play" => RunType::Test,
                    "run" => RunType::Run,
                    m => return Err(format!("mode must be play or run (not {m:?})")),
                };
                let seconds = num("seconds").unwrap_or(10.0).clamp(1.0, 300.0);
                let from = self.mcp.output.next;
                self.start_run(t);
                Ok(Step::Wait(
                    super::Op::Playtest { phase: PlayPhase::Starting, seconds, stop_on_error: flag("stop_on_error", true), from, began: Instant::now() },
                    Duration::from_secs_f64(seconds + 150.0),
                ))
            }
            _ => Err(format!("Unknown tool {tool}")),
        }
    }

    pub(crate) fn mcp_poll_errors(&mut self, op: &mut super::Op) -> Option<ToolResult> {
        match op {
            super::Op::OutWait { since, contains, errors_only, warnings } => {
                let hits: Vec<&OutLine> = self
                    .mcp
                    .output
                    .since(*since)
                    .filter(|l| {
                        let kind_ok = if *errors_only { l.kind == "error" || (*warnings && l.kind == "warn") } else { true };
                        kind_ok && contains.as_ref().is_none_or(|c| l.text.to_lowercase().contains(c)) && !l.text.starts_with(STACK_MARK)
                    })
                    .collect();
                if hits.is_empty() {
                    return None;
                }
                // Give the stack lines that follow an error a frame to arrive.
                let last = hits.last().map(|l| l.seq).unwrap_or(0);
                let all = self.mcp.output.since(*since).filter(|l| l.seq >= hits[0].seq);
                let e = entries(all, true);
                let lines: Vec<J> = hits.iter().map(|l| json!({ "seq": l.seq, "level": l.kind, "text": l.text })).collect();
                Some(ToolResult::json(&json!({ "matched": lines, "errors": e, "next": last + 1, "mode": self.mcp_mode() })))
            }
            super::Op::Playtest { phase, seconds, stop_on_error, from, began } => {
                let errors_now = || self.mcp.output.since(*from).any(|l| l.kind == "error");
                match phase {
                    PlayPhase::Starting => {
                        if self.game.play.is_some() && !self.place_loading() {
                            *phase = PlayPhase::Running { since: Instant::now() };
                        } else if !self.game.is_starting_play() && self.game.play.is_none() && began.elapsed() > Duration::from_secs(3) {
                            return Some(self.mcp_playtest_report(*from, *began, "Play did not start. Output has the reason.", false));
                        }
                        None
                    }
                    PlayPhase::Running { since } => {
                        let early = *stop_on_error && errors_now();
                        if early || since.elapsed().as_secs_f64() >= *seconds || self.game.play.is_none() {
                            if self.game.play.is_some() {
                                self.stop_play();
                            }
                            *phase = PlayPhase::Stopping;
                        }
                        None
                    }
                    PlayPhase::Stopping => {
                        if self.game.play.is_none() {
                            Some(self.mcp_playtest_report(*from, *began, "", true))
                        } else {
                            None
                        }
                    }
                }
            }
            _ => None,
        }
    }

    fn mcp_playtest_report(&self, from: u64, began: Instant, note: &str, started: bool) -> ToolResult {
        let errs = entries(self.mcp.output.since(from), false);
        let warns: Vec<J> = entries(self.mcp.output.since(from), true).into_iter().filter(|e| e["level"] == "warn").take(30).collect();
        let tail: Vec<String> = self.mcp.output.text_since(from, 40);
        let ok = started && errs.is_empty();
        let mut r = ToolResult::json(&json!({
            "ok": ok, "ran_seconds": began.elapsed().as_secs_f32(), "note": note,
            "error_count": errs.len(), "errors": errs, "warnings": warns, "output_tail": tail, "next": self.mcp.output.next,
        }));
        r.is_error = !ok;
        r
    }

    pub(crate) fn mcp_errors_timeout(&mut self, op: &super::Op) -> ToolResult {
        match op {
            super::Op::OutWait { since, .. } => ToolResult::json(&json!({ "matched": [], "errors": [], "timed_out": true, "next": self.mcp.output.next.max(*since), "mode": self.mcp_mode() })),
            super::Op::Playtest { from, began, .. } => {
                if self.game.play.is_some() {
                    self.stop_play();
                }
                self.mcp_playtest_report(*from, *began, "The playtest ran past its time limit and was stopped.", true)
            }
            _ => ToolResult::error("timed out"),
        }
    }
}
