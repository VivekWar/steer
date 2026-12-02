//! `steer hook`: Claude Code runs this for each hook event, with the event JSON
//! on stdin. It forwards the event to the dashboard and exits. It never blocks
//! Claude Code: failures are silent and the timeout is short.

use crate::{http, util};
use serde_json::{Value, json};
use std::io::Read;
use std::time::Duration;

/// Shrink big strings (file contents, command output) before sending.
fn trim(v: &mut Value, depth: usize) {
    match v {
        Value::String(s) if s.len() > 8000 => *s = util::truncate(s, 8000),
        Value::Array(a) if depth < 6 => a.iter_mut().for_each(|x| trim(x, depth + 1)),
        Value::Object(o) if depth < 6 => o.values_mut().for_each(|x| trim(x, depth + 1)),
        _ => {}
    }
}

pub fn run() -> i32 {
    let mut input = String::new();
    if std::io::stdin().take(32 * 1024 * 1024).read_to_string(&mut input).is_err() {
        return 0;
    }
    let Ok(mut v) = serde_json::from_str::<Value>(&input) else { return 0 };
    let event = v["hook_event_name"].as_str().unwrap_or("").to_string();
    let tool = v["tool_name"].as_str().unwrap_or("").to_string();
    if tool == "Read" {
        v["tool_response"] = Value::Null; // file contents are not needed for the activity feed
    }
    trim(&mut v, 0);
    v["steer_project_dir"] = json!(util::project_dir());

    let send = |v: &Value, ms: u64| {
        let _ = http::call(util::port(), "POST", "/api/hook", Some(v), Duration::from_millis(ms));
    };

    match event.as_str() {
        "SessionStart" => {
            util::ensure_server();
            send(&v, 1500);
            let context = format!("{}\n\nDashboard: {}", util::POLICY, util::url());
            let out = json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": context } });
            println!("{out}");
        }
        "PreToolUse" if tool == "AskUserQuestion" => {
            if !util::env_flag("STEER_TERMINAL_QUESTIONS") && util::server_alive() {
                send(&v, 1000);
                let reason = "steer: ask through the steer `ask_decision` tool instead, so the user answers in the steer \
dashboard and the decision is logged. Make one call per question, with options, pros and cons.";
                let out = json!({ "hookSpecificOutput": {
                    "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason } });
                println!("{out}");
            }
        }
        _ => send(&v, 1000),
    }
    0
}
