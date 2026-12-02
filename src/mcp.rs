//! `steer mcp`: the MCP server Claude Code launches (stdio, newline-delimited
//! JSON-RPC). It gives Claude tools that block until the user answers in the
//! dashboard. The waiting happens against the dashboard server, so this
//! process stays tiny and survives dashboard restarts.

use crate::{http, util};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Out = Arc<Mutex<std::io::Stdout>>;
type Active = Arc<Mutex<HashMap<String, (String, Arc<AtomicBool>)>>>;

static SEQ: AtomicU64 = AtomicU64::new(0);
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

fn send(out: &Out, msg: &Value) {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(o, "{msg}");
    let _ = o.flush();
}

fn reply(out: &Out, id: &Value, result: Value) {
    send(out, &json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn text_result(text: &str, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn post(path: &str, body: &Value, timeout: Duration) -> Option<Value> {
    match http::call(util::port(), "POST", path, Some(body), timeout) {
        Ok((200, v)) => Some(v),
        Ok((_, v)) => Some(json!({ "error": v["error"].as_str().unwrap_or("request failed") })),
        Err(_) => None,
    }
}

pub fn run() -> i32 {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let active: Active = Arc::new(Mutex::new(HashMap::new()));
    let dir = util::project_dir();

    // Start the dashboard and keep telling it this project has Claude attached.
    let hb_dir = dir.clone();
    std::thread::spawn(move || {
        util::ensure_server();
        loop {
            if post("/api/heartbeat", &json!({ "dir": hb_dir }), Duration::from_secs(2)).is_none() {
                util::ensure_server();
            }
            std::thread::sleep(Duration::from_secs(60));
        }
    });

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let method = msg["method"].as_str().unwrap_or("");
        let id = msg["id"].clone();
        match method {
            "initialize" => {
                let version = msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18");
                reply(
                    &out,
                    &id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": "steer", "version": util::VERSION },
                        "instructions": util::POLICY,
                    }),
                );
            }
            "ping" => reply(&out, &id, json!({})),
            "tools/list" => reply(&out, &id, json!({ "tools": tools() })),
            "tools/call" => {
                let (out, active, dir) = (out.clone(), active.clone(), dir.clone());
                let params = msg["params"].clone();
                IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    call_tool(&out, &active, &dir, id, &params);
                    IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
                });
            }
            "notifications/cancelled" => {
                let key = msg["params"]["requestId"].to_string();
                if let Some((steer_id, flag)) = active.lock().unwrap_or_else(|e| e.into_inner()).remove(&key) {
                    flag.store(true, Ordering::SeqCst);
                    post("/api/requests/cancel", &json!({ "id": steer_id }), Duration::from_secs(2));
                }
            }
            _ if method.starts_with("notifications/") => {}
            _ if !id.is_null() => send(
                &out,
                &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {method}") } }),
            ),
            _ => {}
        }
    }
    // stdin closed: let quick calls (describe_files) finish; withdraw questions still waiting.
    let deadline = Instant::now() + Duration::from_secs(3);
    while IN_FLIGHT.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    for (steer_id, _) in active.lock().unwrap_or_else(|e| e.into_inner()).values() {
        post("/api/requests/cancel", &json!({ "id": steer_id }), Duration::from_secs(1));
    }
    post("/api/heartbeat", &json!({ "dir": dir, "bye": true }), Duration::from_secs(1));
    0
}

fn call_tool(out: &Out, active: &Active, dir: &str, id: Value, params: &Value) {
    let name = params["name"].as_str().unwrap_or("");
    let args = &params["arguments"];
    let progress = params["_meta"]["progressToken"].clone();
    let result = match name {
        "ask_decision" => match validate_decision(args) {
            Ok(()) => wait_for_user(out, active, dir, &id, "decision", args, &progress),
            Err(e) => Some(text_result(&e, true)),
        },
        "propose_changes" => match validate_plan(args) {
            Ok(()) => wait_for_user(out, active, dir, &id, "plan", args, &progress),
            Err(e) => Some(text_result(&e, true)),
        },
        "describe_files" => Some(describe_files(dir, args)),
        "open_dashboard" => {
            let up = util::ensure_server();
            if up {
                util::open_browser(&util::url());
            }
            let msg = if up { format!("Opened {}", util::url()) } else { "The steer dashboard could not be started.".into() };
            Some(text_result(&msg, !up))
        }
        _ => Some(text_result(&format!("Unknown tool {name}"), true)),
    };
    if let Some(r) = result {
        reply(out, &id, r);
    }
}

fn validate_decision(a: &Value) -> Result<(), String> {
    if a["question"].as_str().is_none_or(|q| q.trim().is_empty()) {
        return Err("`question` is required.".into());
    }
    let n = a["options"].as_array().map(|o| o.len()).unwrap_or(0);
    if !(2..=6).contains(&n) {
        return Err("Give 2 to 6 `options`. If there is only one sensible option, it is not a decision: just do it.".into());
    }
    if a["options"].as_array().into_iter().flatten().any(|o| o["label"].as_str().is_none_or(|l| l.trim().is_empty())) {
        return Err("Every option needs a `label`.".into());
    }
    Ok(())
}

fn validate_plan(a: &Value) -> Result<(), String> {
    if a["goal"].as_str().is_none_or(|g| g.trim().is_empty()) {
        return Err("`goal` is required.".into());
    }
    let files = a["files"].as_array().map(|f| f.len()).unwrap_or(0);
    if files == 0 {
        return Err("List every file you will create, modify, delete or rename in `files`.".into());
    }
    Ok(())
}

fn describe_files(dir: &str, args: &Value) -> Value {
    let body = json!({ "dir": dir, "by": "claude", "files": args["files"] });
    if !util::ensure_server() {
        return text_result("The steer dashboard is unreachable; purposes were not saved.", true);
    }
    match post("/api/purposes", &body, Duration::from_secs(5)) {
        Some(v) if v["error"].is_null() => {
            let kept = v["kept"].as_array().map(|k| k.len()).unwrap_or(0);
            let mut msg = format!("Saved {} file purpose(s) to .decisions/filemap.json.", v["saved"]);
            if kept > 0 {
                msg.push_str(&format!(" Kept the user's own description for: {}.", v["kept"]));
            }
            text_result(&msg, false)
        }
        Some(v) => text_result(&format!("Not saved: {}", v["error"]), true),
        None => text_result("The steer dashboard is unreachable; purposes were not saved.", true),
    }
}

/// Post the question, then long-poll until the user answers. Returns None if
/// Claude Code cancelled the call (a cancelled request gets no response).
fn wait_for_user(out: &Out, active: &Active, dir: &str, rpc_id: &Value, kind: &str, payload: &Value, progress: &Value) -> Option<Value> {
    let steer_id = format!("{:x}-{:x}-{}", util::now_ms(), std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst));
    let cancelled = Arc::new(AtomicBool::new(false));
    active.lock().unwrap_or_else(|e| e.into_inner()).insert(rpc_id.to_string(), (steer_id.clone(), cancelled.clone()));
    let create = json!({ "id": steer_id, "dir": dir, "kind": kind, "payload": payload });
    let unreachable = || {
        Some(text_result(
            "The steer dashboard is unreachable, so the user could not be asked. Tell the user, then ask this in the terminal instead.",
            true,
        ))
    };

    let mut created = false;
    let mut failures = 0;
    let started = Instant::now();
    let mut last_progress = Instant::now();
    let result = loop {
        if cancelled.load(Ordering::SeqCst) {
            break None;
        }
        if !created {
            match post("/api/requests", &create, Duration::from_secs(5)) {
                Some(v) if v["error"].is_null() => created = true,
                Some(v) => break Some(text_result(&format!("steer rejected the request: {}", v["error"]), true)),
                None => {
                    failures += 1;
                    if failures > 4 || !util::ensure_server() {
                        break unreachable();
                    }
                    continue;
                }
            }
        }
        let path = format!("/api/requests/wait?id={}", http::percent_encode(&steer_id));
        match http::call(util::port(), "GET", &path, None, Duration::from_secs(35)) {
            Ok((200, v)) => {
                failures = 0;
                match v["status"].as_str() {
                    Some("answered") => break Some(text_result(v["text"].as_str().unwrap_or(""), false)),
                    Some("cancelled") => break None,
                    Some("unknown") => created = false, // dashboard restarted: ask again
                    _ => {}
                }
            }
            _ => {
                failures += 1;
                if failures > 4 || !util::ensure_server() {
                    break unreachable();
                }
                created = false;
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        if !progress.is_null() && last_progress.elapsed() > Duration::from_secs(20) {
            last_progress = Instant::now();
            let n = started.elapsed().as_secs();
            send(
                out,
                &json!({ "jsonrpc": "2.0", "method": "notifications/progress",
                         "params": { "progressToken": progress, "progress": n, "message": "Waiting for the user in the steer dashboard" } }),
            );
        }
    };
    active.lock().unwrap_or_else(|e| e.into_inner()).remove(&rpc_id.to_string());
    if result.is_none() && !cancelled.load(Ordering::SeqCst) {
        // Withdrawn from the dashboard side (should not happen) — still answer Claude.
        return Some(text_result("The question was withdrawn before the user answered.", true));
    }
    result
}

fn tools() -> Value {
    json!([
        {
            "name": "ask_decision",
            "title": "Ask the user to decide",
            "description": "Ask the user to make one decision in the steer dashboard and wait for the answer. \
Use this for every choice between reasonable alternatives (architecture, libraries, data model, API shape, naming, UX, \
error handling, testing, trade-offs, or anything the request leaves open) instead of choosing yourself. \
One decision per call. Options must be genuinely different, each with honest pros and cons. \
Returns the user's choice and reasoning; follow it exactly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "The decision, phrased as a question. Short and specific." },
                    "context": { "type": "string", "description": "Why this decision comes up now and what it affects, in 1-4 sentences. Mention files involved." },
                    "category": { "type": "string", "enum": ["architecture", "library", "data-model", "api", "naming", "ux", "error-handling", "testing", "performance", "security", "tooling", "scope", "other"] },
                    "options": {
                        "type": "array", "minItems": 2, "maxItems": 6,
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string", "description": "Short name of the option." },
                                "description": { "type": "string", "description": "What choosing it means concretely in this project." },
                                "pros": { "type": "array", "items": { "type": "string" } },
                                "cons": { "type": "array", "items": { "type": "string" } }
                            },
                            "required": ["label", "description"]
                        }
                    },
                    "recommended": { "type": "string", "description": "Label of the option you would pick. Hidden from the user unless they reveal it." },
                    "multi_select": { "type": "boolean", "description": "True if several options can be chosen together." }
                },
                "required": ["question", "options"]
            }
        },
        {
            "name": "propose_changes",
            "title": "Propose file changes for approval",
            "description": "Before creating, modifying, deleting or renaming files, show the user the plan in the steer dashboard \
and wait for approval. List every file. The user may approve, exclude files, comment per file, or send the plan back. \
Only do what was approved.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "string", "description": "What this change achieves, in one line." },
                    "approach": { "type": "string", "description": "How you will do it, in a few sentences. Reference decisions already made (e.g. D-003)." },
                    "steps": { "type": "array", "items": { "type": "string" }, "description": "Ordered steps you will take." },
                    "files": {
                        "type": "array", "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Path relative to the project root." },
                                "action": { "type": "string", "enum": ["create", "modify", "delete", "rename"] },
                                "purpose": { "type": "string", "description": "What this file is for, in one line (the file's role, not this change)." },
                                "change": { "type": "string", "description": "What will change in it and why." }
                            },
                            "required": ["path", "action", "change"]
                        }
                    },
                    "risks": { "type": "array", "items": { "type": "string" }, "description": "Anything that could break or needs attention." }
                },
                "required": ["goal", "files"]
            }
        },
        {
            "name": "describe_files",
            "title": "Record what files are for",
            "description": "Save a one-line purpose for files so the user always knows what each file does. Call it after creating \
files and whenever you work out what an undescribed file does. Descriptions the user wrote are never overwritten. Returns immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "files": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "purpose": { "type": "string", "description": "One line: the file's role in the project." }
                            },
                            "required": ["path", "purpose"]
                        }
                    }
                },
                "required": ["files"]
            }
        },
        {
            "name": "open_dashboard",
            "title": "Open the steer dashboard",
            "description": "Open the steer dashboard in the user's browser.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}
