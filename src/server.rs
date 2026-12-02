//! `steer serve`: the localhost dashboard. One process for all projects.
//!
//! Thread per connection (small stacks), one mutex-guarded state, and a
//! condvar that wakes long-polls (MCP waiting for an answer) and the
//! server-sent-events stream that keeps the browser live.

use crate::{http, store, util};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const APP_CSS: &str = include_str!("../ui/app.css");
const FAVICON: &str = include_str!("../ui/favicon.svg");

const ACTIVITY_CAP: usize = 400;
const FIELD_CAP: usize = 6000;
const MAX_FILES: usize = 20_000;
const CONNECTED_WINDOW: Duration = Duration::from_secs(150);

struct Project {
    name: String,
    phase: String,
    phase_detail: String,
    phase_at: Instant,
    sessions: BTreeMap<String, u64>,
    mcp_seen: Option<Instant>,
    activity: VecDeque<Value>,
    touched: BTreeMap<String, String>,
    updated: u64,
    rev_activity: u64,
    rev_files: u64,
    rev_decisions: u64,
}

impl Project {
    fn new(dir: &str) -> Self {
        Project {
            name: Path::new(dir).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dir.to_string()),
            phase: String::new(),
            phase_detail: String::new(),
            phase_at: Instant::now(),
            sessions: BTreeMap::new(),
            mcp_seen: None,
            activity: VecDeque::new(),
            touched: BTreeMap::new(),
            updated: 0,
            rev_activity: 0,
            rev_files: 0,
            rev_decisions: 0,
        }
    }

    fn set_phase(&mut self, phase: &str, detail: &str) {
        self.phase = phase.to_string();
        self.phase_detail = detail.to_string();
        self.phase_at = Instant::now();
    }
}

#[derive(PartialEq)]
enum ReqState {
    Pending,
    Answered,
    Cancelled,
}

struct Req {
    id: String,
    dir: String,
    kind: String,
    payload: Value,
    created: u64,
    state: ReqState,
    result: String,
    resolved_at: Option<Instant>,
}

struct State {
    version: u64,
    projects: BTreeMap<String, Project>,
    order: Vec<String>,
    requests: Vec<Req>,
    sse_clients: usize,
    last_activity: Instant,
    last_browser_open: Option<Instant>,
    event_seq: u64,
}

impl State {
    fn bump(&mut self) {
        self.version += 1;
        self.last_activity = Instant::now();
    }

    fn project(&mut self, dir: &str) -> &mut Project {
        if !self.projects.contains_key(dir) {
            self.projects.insert(dir.to_string(), Project::new(dir));
        }
        if !self.order.iter().any(|d| d == dir) {
            self.order.push(dir.to_string());
            store::save_registry(&self.order);
        }
        self.projects.get_mut(dir).expect("just inserted")
    }

    fn push_event(&mut self, dir: &str, mut ev: Value) {
        self.event_seq += 1;
        ev["id"] = json!(self.event_seq);
        ev["t"] = json!(util::now_ms());
        let p = self.project(dir);
        p.activity.push_back(ev);
        while p.activity.len() > ACTIVITY_CAP {
            p.activity.pop_front();
        }
        p.rev_activity += 1;
        p.updated = util::now_ms();
    }

    fn pending_for(&self, dir: &str) -> usize {
        self.requests.iter().filter(|r| r.dir == dir && r.state == ReqState::Pending).count()
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run a mutation, bump the version and wake every waiter.
    fn mutate<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut st = self.lock();
        let out = f(&mut st);
        st.bump();
        drop(st);
        self.changed.notify_all();
        out
    }
}

type S = Arc<Shared>;

pub fn run() -> i32 {
    let port = util::port();
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("steer: cannot listen on 127.0.0.1:{port}: {e}");
            return 1;
        }
    };
    let mut st = State {
        version: 1,
        projects: BTreeMap::new(),
        order: Vec::new(),
        requests: Vec::new(),
        sse_clients: 0,
        last_activity: Instant::now(),
        last_browser_open: None,
        event_seq: 0,
    };
    for dir in store::load_registry() {
        if Path::new(&dir).is_dir() {
            st.projects.insert(dir.clone(), Project::new(&dir));
            st.order.push(dir);
        }
    }
    let shared: S = Arc::new(Shared { state: Mutex::new(st), changed: Condvar::new() });
    eprintln!("steer {} listening on {}", util::VERSION, util::url());

    let watchdog = shared.clone();
    std::thread::spawn(move || watchdog_loop(watchdog));

    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let s = shared.clone();
        let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || handle(s, stream));
    }
    0
}

/// Drops answered requests after a while and exits when nothing has used the
/// server for STEER_IDLE_MINUTES (default 60, 0 = never). Hooks and MCP start
/// it again on demand.
fn watchdog_loop(sh: S) {
    let idle_minutes: u64 = std::env::var("STEER_IDLE_MINUTES").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    loop {
        std::thread::sleep(Duration::from_secs(30));
        let mut st = sh.lock();
        st.requests.retain(|r| r.resolved_at.is_none_or(|t| t.elapsed() < Duration::from_secs(600)));
        if idle_minutes == 0 {
            continue;
        }
        let pending = st.requests.iter().any(|r| r.state == ReqState::Pending);
        let mcp_live = st.projects.values().any(|p| p.mcp_seen.is_some_and(|t| t.elapsed() < CONNECTED_WINDOW));
        if !pending && !mcp_live && st.sse_clients == 0 && st.last_activity.elapsed() > Duration::from_secs(idle_minutes * 60) {
            eprintln!("steer: idle for {idle_minutes} min, exiting");
            std::process::exit(0);
        }
    }
}

fn host_ok(req: &http::Request) -> bool {
    let port = util::port();
    let host = req.header("host").unwrap_or("");
    [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].iter().any(|h| h == host)
}

fn origin_ok(req: &http::Request) -> bool {
    let port = util::port();
    match req.header("origin") {
        None => true,
        Some(o) => o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}"),
    }
}

fn handle(sh: S, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(req) = http::read_request(&stream) else { return };
    let _ = stream.set_read_timeout(None);
    // Blocks DNS-rebinding and cross-site requests: only our own page may talk to us.
    if !host_ok(&req) || !origin_ok(&req) {
        return http::respond(&stream, 403, "text/plain", b"forbidden");
    }
    let ok = |v: Value| http::respond_json(&stream, 200, &v);
    let not_found = || http::respond_json(&stream, 404, &json!({"error": "not found"}));

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            http::respond(&stream, 200, "text/html; charset=utf-8", INDEX_HTML.as_bytes())
        }
        ("GET", "/app.js") => http::respond(&stream, 200, "text/javascript; charset=utf-8", APP_JS.as_bytes()),
        ("GET", "/app.css") => http::respond(&stream, 200, "text/css; charset=utf-8", APP_CSS.as_bytes()),
        ("GET", "/favicon.svg") => http::respond(&stream, 200, "image/svg+xml", FAVICON.as_bytes()),
        ("GET", "/api/health") => ok(json!({"ok": true, "version": util::VERSION})),
        ("GET", "/api/state") => ok(snapshot(&sh.lock())),
        ("GET", "/api/events") => sse(&sh, &stream),
        ("GET", "/api/activity") => {
            let st = sh.lock();
            match req.q("dir").and_then(|d| st.projects.get(d)) {
                Some(p) => ok(json!({ "events": p.activity.iter().collect::<Vec<_>>() })),
                None => not_found(),
            }
        }
        ("GET", "/api/decisions") => match known_dir(&sh, req.q("dir")) {
            Some(dir) => ok(json!({ "records": store::load_records(&dir) })),
            None => not_found(),
        },
        ("GET", "/api/files") => match known_dir(&sh, req.q("dir")) {
            Some(dir) => {
                let touched = sh.lock().projects.get(&dir).map(|p| p.touched.clone()).unwrap_or_default();
                ok(list_files(&dir, &touched))
            }
            None => not_found(),
        },
        ("GET", "/api/file") => match (known_dir(&sh, req.q("dir")), req.q("path")) {
            (Some(dir), Some(path)) => ok(read_file(&dir, path)),
            _ => not_found(),
        },
        ("POST", "/api/purposes") => {
            let v = req.json();
            let Some(dir) = known_or_new(&sh, v["dir"].as_str()) else { return not_found() };
            let by = if v["by"] == "claude" { "claude" } else { "you" };
            let items: Vec<(String, String)> = v["files"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|f| Some((f["path"].as_str()?.to_string(), f["purpose"].as_str().unwrap_or("").to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let kept = store::set_purposes(&dir, &items, by);
            sh.mutate(|st| st.project(&dir).rev_files += 1);
            ok(json!({ "saved": items.len() - kept.len(), "kept": kept }))
        }
        ("POST", "/api/hook") => {
            let v = req.json();
            sh.mutate(|st| on_hook(st, &v));
            ok(json!({"ok": true}))
        }
        ("POST", "/api/heartbeat") => {
            let v = req.json();
            if let Some(dir) = v["dir"].as_str() {
                let bye = v["bye"].as_bool().unwrap_or(false);
                sh.mutate(|st| st.project(dir).mcp_seen = if bye { None } else { Some(Instant::now()) });
            }
            ok(json!({"ok": true}))
        }
        ("POST", "/api/requests") => {
            let v = req.json();
            match create_request(&sh, &v) {
                Ok(()) => ok(json!({"ok": true})),
                Err(e) => http::respond_json(&stream, 400, &json!({ "error": e })),
            }
        }
        ("GET", "/api/requests/wait") => ok(wait_request(&sh, req.q("id").unwrap_or(""))),
        ("POST", "/api/requests/answer") => {
            let v = req.json();
            match answer_request(&sh, v["id"].as_str().unwrap_or(""), &v["answer"]) {
                Ok(()) => ok(json!({"ok": true})),
                Err(e) => http::respond_json(&stream, 409, &json!({ "error": e })),
            }
        }
        ("POST", "/api/requests/cancel") => {
            let id = req.json()["id"].as_str().unwrap_or("").to_string();
            sh.mutate(|st| {
                if let Some(r) = st.requests.iter_mut().find(|r| r.id == id && r.state == ReqState::Pending) {
                    r.state = ReqState::Cancelled;
                    r.resolved_at = Some(Instant::now());
                    let dir = r.dir.clone();
                    st.push_event(&dir, json!({"kind": "note", "title": "Claude withdrew a question (interrupted)"}));
                }
            });
            ok(json!({"ok": true}))
        }
        ("POST", "/api/projects/forget") => {
            let dir = req.json()["dir"].as_str().unwrap_or("").to_string();
            sh.mutate(|st| {
                st.projects.remove(&dir);
                st.order.retain(|d| d != &dir);
                store::save_registry(&st.order);
            });
            ok(json!({"ok": true}))
        }
        ("POST", "/api/shutdown") => {
            ok(json!({"ok": true}));
            std::process::exit(0);
        }
        _ => not_found(),
    }
}

fn known_dir(sh: &S, dir: Option<&str>) -> Option<String> {
    let dir = dir?;
    sh.lock().projects.contains_key(dir).then(|| dir.to_string())
}

/// Requests from Claude's side may introduce a new project; it must be a real directory.
fn known_or_new(sh: &S, dir: Option<&str>) -> Option<String> {
    let dir = dir?;
    if sh.lock().projects.contains_key(dir) {
        return Some(dir.to_string());
    }
    Path::new(dir).is_dir().then(|| dir.to_string())
}

fn snapshot(st: &State) -> Value {
    let mut projects: Vec<Value> = st
        .order
        .iter()
        .filter_map(|dir| st.projects.get(dir).map(|p| (dir, p)))
        .map(|(dir, p)| {
            let pending = st.pending_for(dir);
            let connected = p.mcp_seen.is_some_and(|t| t.elapsed() < CONNECTED_WINDOW) || !p.sessions.is_empty();
            let (status, detail) = if pending > 0 {
                ("needs_you", format!("{pending} waiting for you"))
            } else {
                match p.phase.as_str() {
                    "permission" => ("permission", p.phase_detail.clone()),
                    "working" if p.phase_at.elapsed() < Duration::from_secs(600) => ("working", "Working".to_string()),
                    "ended" | "" if !connected => ("offline", "No active session".to_string()),
                    _ => ("idle", if p.phase_detail.is_empty() { "Idle".into() } else { p.phase_detail.clone() }),
                }
            };
            json!({
                "dir": dir, "name": p.name, "status": status, "detail": detail,
                "connected": connected, "pending": pending, "sessions": p.sessions.len(),
                "updated": p.updated,
                "revs": { "activity": p.rev_activity, "files": p.rev_files, "decisions": p.rev_decisions },
            })
        })
        .collect();
    projects.sort_by(|a, b| {
        (b["pending"].as_u64() > Some(0))
            .cmp(&(a["pending"].as_u64() > Some(0)))
            .then(b["updated"].as_u64().cmp(&a["updated"].as_u64()))
    });
    let requests: Vec<Value> = st
        .requests
        .iter()
        .filter(|r| r.state == ReqState::Pending)
        .map(|r| json!({ "id": r.id, "dir": r.dir, "kind": r.kind, "payload": r.payload, "created": r.created }))
        .collect();
    json!({ "version": st.version, "server": { "version": util::VERSION }, "projects": projects, "requests": requests })
}

fn sse(sh: &S, stream: &TcpStream) {
    let mut out = stream;
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n";
    if out.write_all(head.as_bytes()).is_err() {
        return;
    }
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut st = sh.lock();
    st.sse_clients += 1;
    let mut seen = 0;
    loop {
        let msg = if st.version != seen {
            seen = st.version;
            format!("data: {seen}\n\n")
        } else {
            let (guard, timeout) = sh.changed.wait_timeout(st, Duration::from_secs(20)).unwrap_or_else(|e| e.into_inner());
            st = guard;
            if !timeout.timed_out() {
                continue;
            }
            ": ping\n\n".to_string()
        };
        drop(st);
        let failed = out.write_all(msg.as_bytes()).and_then(|_| out.flush()).is_err();
        st = sh.lock();
        if failed {
            break;
        }
    }
    st.sse_clients -= 1;
}

// ---------------------------------------------------------------- hooks

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn cap(v: &Value) -> String {
    util::truncate(s(v), FIELD_CAP)
}

fn on_hook(st: &mut State, v: &Value) {
    let dir = match v["steer_project_dir"].as_str().or_else(|| v["cwd"].as_str()) {
        Some(d) if !d.is_empty() => d.to_string(),
        _ => return,
    };
    let session: String = s(&v["session_id"]).chars().take(8).collect();
    let event = s(&v["hook_event_name"]);
    let now = util::now_ms();
    let mut ev: Option<Value> = None;
    {
        let p = st.project(&dir);
        p.updated = now;
        match event {
            "SessionStart" => {
                p.sessions.insert(session.clone(), now);
                p.set_phase("idle", "Session started");
                ev = Some(json!({ "kind": "session", "title": format!("Session started ({})", s(&v["source"])) }));
            }
            "SessionEnd" => {
                p.sessions.remove(&session);
                if p.sessions.is_empty() {
                    p.set_phase("ended", "");
                }
                ev = Some(json!({ "kind": "session", "title": "Session ended" }));
            }
            "UserPromptSubmit" => {
                p.sessions.entry(session.clone()).or_insert(now);
                p.set_phase("working", "");
                ev = Some(json!({ "kind": "prompt", "title": "You asked", "text": cap(&v["prompt"]) }));
            }
            "PostToolUse" => {
                p.sessions.entry(session.clone()).or_insert(now);
                p.set_phase("working", "");
                if let Some((e, touched)) = tool_event(&dir, v) {
                    if let Some((path, flag)) = touched {
                        let flag = if p.touched.get(&path).is_some_and(|f| f == "A") { "A" } else { flag };
                        p.touched.insert(path, flag.to_string());
                        p.rev_files += 1;
                    }
                    ev = Some(e);
                }
            }
            "PreToolUse" if s(&v["tool_name"]) == "AskUserQuestion" => {
                ev = Some(json!({ "kind": "note", "title": "Claude tried to ask in the terminal; redirected here" }));
            }
            "Notification" => {
                let msg = s(&v["message"]);
                let phase = if msg.to_lowercase().contains("permission") { "permission" } else { "idle" };
                p.set_phase(phase, msg);
                ev = Some(json!({ "kind": "notify", "title": msg }));
            }
            "Stop" => {
                p.set_phase("idle", "Finished, waiting for your next prompt");
                ev = Some(json!({ "kind": "stop", "title": "Claude finished responding" }));
            }
            _ => {}
        }
    }
    if let Some(mut e) = ev {
        e["session"] = json!(session);
        st.push_event(&dir, e);
    }
}

type Touched = Option<(String, &'static str)>;

fn tool_event(dir: &str, v: &Value) -> Option<(Value, Touched)> {
    let tool = s(&v["tool_name"]);
    let inp = &v["tool_input"];
    let res = &v["tool_response"];
    let path_of = |key: &str| util::rel_path(dir, s(&inp[key]));
    let out = match tool {
        "Edit" => {
            let path = path_of("file_path");
            let edits = json!([{ "old": cap(&inp["old_string"]), "new": cap(&inp["new_string"]) }]);
            (json!({ "kind": "edit", "title": "Edited", "path": path, "edits": edits }), Some((path, "M")))
        }
        "MultiEdit" => {
            let path = path_of("file_path");
            let edits: Vec<Value> = inp["edits"]
                .as_array()
                .map(|a| a.iter().take(20).map(|e| json!({ "old": cap(&e["old_string"]), "new": cap(&e["new_string"]) })).collect())
                .unwrap_or_default();
            (json!({ "kind": "edit", "title": "Edited", "path": path, "edits": edits }), Some((path, "M")))
        }
        "Write" => {
            let path = path_of("file_path");
            let created = s(&res["type"]) == "create";
            let title = if created { "Created" } else { "Rewrote" };
            let flag = if created { "A" } else { "M" };
            (json!({ "kind": "write", "title": title, "path": path, "content": cap(&inp["content"]) }), Some((path, flag)))
        }
        "NotebookEdit" => {
            let path = path_of("notebook_path");
            let edits = json!([{ "old": "", "new": cap(&inp["new_source"]) }]);
            (json!({ "kind": "edit", "title": "Edited notebook", "path": path, "edits": edits }), Some((path, "M")))
        }
        "Read" => (json!({ "kind": "read", "title": "Read", "path": path_of("file_path") }), None),
        "Bash" => {
            let mut output = s(&res["stdout"]).to_string();
            let err = s(&res["stderr"]);
            if !err.is_empty() {
                output.push_str(if output.is_empty() { "" } else { "\n" });
                output.push_str(err);
            }
            (
                json!({
                    "kind": "bash", "title": if inp["description"].is_string() { s(&inp["description"]).to_string() } else { "Ran a command".into() },
                    "command": util::truncate(s(&inp["command"]), 2000), "output": util::truncate(&output, 4000),
                }),
                None,
            )
        }
        "Grep" => (json!({ "kind": "search", "title": "Searched code for", "text": s(&inp["pattern"]), "path": s(&inp["path"]) }), None),
        "Glob" => (json!({ "kind": "search", "title": "Looked for files", "text": s(&inp["pattern"]) }), None),
        "WebFetch" => (json!({ "kind": "web", "title": "Fetched", "text": s(&inp["url"]) }), None),
        "WebSearch" => (json!({ "kind": "web", "title": "Searched the web for", "text": s(&inp["query"]) }), None),
        "Task" | "Agent" => (json!({ "kind": "agent", "title": "Started a subagent", "text": s(&inp["description"]) }), None),
        "TodoWrite" => {
            let todos: Vec<Value> = inp["todos"]
                .as_array()
                .map(|a| a.iter().map(|t| json!({ "text": s(&t["content"]), "status": s(&t["status"]) })).collect())
                .unwrap_or_default();
            (json!({ "kind": "todo", "title": "Updated the task list", "todos": todos }), None)
        }
        t if t.starts_with("mcp__") && t.contains("steer") => return None,
        t => (json!({ "kind": "tool", "title": format!("Used {t}"), "text": util::truncate(&inp.to_string(), 600) }), None),
    };
    Some(out)
}

// ------------------------------------------------------------- requests

fn create_request(sh: &S, v: &Value) -> Result<(), String> {
    let id = v["id"].as_str().filter(|s| !s.is_empty() && s.len() < 80).ok_or("missing id")?.to_string();
    let dir = v["dir"].as_str().filter(|d| Path::new(d).is_dir()).ok_or("dir is not a directory")?.to_string();
    let kind = match v["kind"].as_str() {
        Some("decision") => "decision",
        Some("plan") => "plan",
        _ => return Err("kind must be decision or plan".into()),
    };
    let open_browser = sh.mutate(|st| {
        if st.requests.iter().any(|r| r.id == id) {
            return false; // idempotent: MCP retries after a server restart or network blip
        }
        let payload = v["payload"].clone();
        let title = if kind == "decision" {
            format!("Asked: {}", s(&payload["question"]))
        } else {
            format!("Proposed changes: {}", s(&payload["goal"]))
        };
        st.requests.push(Req {
            id: id.clone(),
            dir: dir.clone(),
            kind: kind.to_string(),
            payload,
            created: util::now_ms(),
            state: ReqState::Pending,
            result: String::new(),
            resolved_at: None,
        });
        st.push_event(&dir, json!({ "kind": "ask", "title": title }));
        let p = st.project(&dir);
        p.mcp_seen = Some(Instant::now());
        let recently_opened = st.last_browser_open.is_some_and(|t| t.elapsed() < Duration::from_secs(30));
        let open = st.sse_clients == 0 && !recently_opened;
        if open {
            st.last_browser_open = Some(Instant::now());
        }
        open
    });
    if open_browser {
        util::open_browser(&util::url());
    }
    Ok(())
}

fn wait_request(sh: &S, id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut st = sh.lock();
    loop {
        match st.requests.iter().find(|r| r.id == id) {
            None => return json!({ "status": "unknown" }),
            Some(r) if r.state == ReqState::Answered => return json!({ "status": "answered", "text": r.result }),
            Some(r) if r.state == ReqState::Cancelled => return json!({ "status": "cancelled" }),
            Some(_) => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return json!({ "status": "pending" });
        }
        st = sh.changed.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
    }
}

fn answer_request(sh: &S, id: &str, answer: &Value) -> Result<(), String> {
    let (dir, kind, payload) = {
        let st = sh.lock();
        let r = st.requests.iter().find(|r| r.id == id).ok_or("unknown request")?;
        if r.state != ReqState::Pending {
            return Err("already answered or withdrawn".into());
        }
        (r.dir.clone(), r.kind.clone(), r.payload.clone())
    };
    let now = util::now_ms();
    let dismissed = answer["dismissed"].as_bool().unwrap_or(false);
    let (result, summary) = if dismissed {
        (
            "The user dismissed this in the steer dashboard without answering. Do not proceed on your own \
             assumption; ask them in the terminal what they want."
                .to_string(),
            "You dismissed a question".to_string(),
        )
    } else if kind == "decision" {
        let rid = store::next_id(&dir, "D");
        let (md, text, summary) = render_decision(&rid, &payload, answer, now);
        let record = json!({ "id": rid, "kind": "decision", "t": now, "payload": payload, "answer": answer });
        store::append_record(&dir, &record, &md);
        (text, summary)
    } else {
        let rid = store::next_id(&dir, "P");
        let (md, text, summary) = render_plan(&rid, &payload, answer, now);
        let record = json!({ "id": rid, "kind": "plan", "t": now, "payload": payload, "answer": answer });
        store::append_record(&dir, &record, &md);
        if answer["verdict"] == "approve" {
            save_plan_purposes(&dir, &payload, answer);
        }
        (text, summary)
    };
    sh.mutate(|st| {
        if let Some(r) = st.requests.iter_mut().find(|r| r.id == id) {
            r.state = ReqState::Answered;
            r.result = result;
            r.resolved_at = Some(Instant::now());
        }
        st.push_event(&dir, json!({ "kind": "answer", "title": summary }));
        let p = st.project(&dir);
        p.rev_decisions += 1;
        p.rev_files += 1;
    });
    Ok(())
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_decision(id: &str, p: &Value, a: &Value, now: u64) -> (String, String, String) {
    let question = one_line(s(&p["question"]));
    let chosen = str_list(&a["choice"]);
    let custom = s(&a["custom"]).trim().to_string();
    let note = s(&a["note"]).trim().to_string();

    let mut md = format!("\n## {id} · {question}\n_{}", util::utc_string(now));
    if let Some(c) = p["category"].as_str() {
        md.push_str(&format!(" · {c}"));
    }
    md.push_str("_\n\n");
    if !s(&p["context"]).is_empty() {
        md.push_str(&format!("{}\n\n", s(&p["context"]).trim()));
    }
    md.push_str("Options considered:\n");
    for o in p["options"].as_array().into_iter().flatten() {
        let label = one_line(s(&o["label"]));
        let mark = if chosen.contains(&label) { " (chosen)" } else { "" };
        md.push_str(&format!("- **{label}**{mark}"));
        if !s(&o["description"]).is_empty() {
            md.push_str(&format!(": {}", one_line(s(&o["description"]))));
        }
        md.push('\n');
    }
    md.push('\n');
    if !chosen.is_empty() {
        md.push_str(&format!("**Decision:** {}\n", chosen.join(", ")));
    }
    if !custom.is_empty() {
        md.push_str(&format!("**Decision (own words):** {custom}\n"));
    }
    if !note.is_empty() {
        md.push_str(&format!("**Why:** {note}\n"));
    }
    if let Some(r) = p["recommended"].as_str() {
        let seen = if a["revealed"].as_bool().unwrap_or(false) { "seen before deciding" } else { "not seen before deciding" };
        md.push_str(&format!("Claude's pick: {} ({seen})\n", one_line(r)));
    }

    let mut text = format!("Decision {id} is recorded in .decisions/log.md.\n");
    if !chosen.is_empty() {
        text.push_str(&format!("The user chose: {}\n", chosen.join(", ")));
    }
    if !custom.is_empty() {
        let lead = if chosen.is_empty() { "The user did not pick a listed option. Their answer" } else { "They added" };
        text.push_str(&format!("{lead}: {custom}\n"));
    }
    if !note.is_empty() {
        text.push_str(&format!("Their reasoning: {note}\n"));
    }
    text.push_str("Follow this decision exactly. If it leaves something open, ask again rather than assuming.");

    let summary = if !chosen.is_empty() {
        format!("You chose {} for “{question}”", chosen.join(", "))
    } else {
        format!("You answered “{question}”")
    };
    (md, text, summary)
}

fn render_plan(id: &str, p: &Value, a: &Value, now: u64) -> (String, String, String) {
    let goal = one_line(s(&p["goal"]));
    let approved = a["verdict"] == "approve";
    let excluded = str_list(&a["excluded"]);
    let comment = s(&a["comment"]).trim().to_string();
    let file_comment = |path: &str| a["comments"][path].as_str().map(str::trim).filter(|c| !c.is_empty()).map(String::from);

    let verdict = if approved { "approved" } else { "changes requested" };
    let mut md = format!("\n## {id} · Plan: {goal} ({verdict})\n_{}_\n\n", util::utc_string(now));
    if !s(&p["approach"]).is_empty() {
        md.push_str(&format!("{}\n\n", s(&p["approach"]).trim()));
    }
    md.push_str("Files:\n");
    let mut text_files = String::new();
    for f in p["files"].as_array().into_iter().flatten() {
        let path = s(&f["path"]);
        let action = s(&f["action"]);
        let out = excluded.iter().any(|e| e == path);
        let box_ = if out { "[ ]" } else { "[x]" };
        md.push_str(&format!("- {box_} {action} `{path}`: {}\n", one_line(s(&f["change"]))));
        if let Some(c) = file_comment(path) {
            md.push_str(&format!("  - Your note: {c}\n"));
            text_files.push_str(&format!("- {path}: {c}\n"));
        }
    }
    if !comment.is_empty() {
        md.push_str(&format!("\n**Feedback:** {comment}\n"));
    }

    let mut text = if approved {
        format!("Plan {id} is approved. Implement it as proposed.\n")
    } else {
        format!(
            "Plan {id} is NOT approved; the user wants changes. Do not modify any files yet. \
             Revise the plan using the feedback below and call propose_changes again.\n"
        )
    };
    if approved && !excluded.is_empty() {
        text.push_str(&format!("Do not touch these files, the user excluded them: {}\n", excluded.join(", ")));
    }
    if !text_files.is_empty() {
        text.push_str(&format!("Notes on specific files:\n{text_files}"));
    }
    if !comment.is_empty() {
        text.push_str(&format!("Overall feedback: {comment}\n"));
    }
    let summary = format!("You {} the plan “{goal}”", if approved { "approved" } else { "sent back" });
    (md, text, summary)
}

fn save_plan_purposes(dir: &str, p: &Value, a: &Value) {
    let excluded = str_list(&a["excluded"]);
    let mut claude = Vec::new();
    let mut yours = Vec::new();
    for f in p["files"].as_array().into_iter().flatten() {
        let path = s(&f["path"]).to_string();
        if excluded.contains(&path) || f["action"] == "delete" {
            continue;
        }
        if let Some(edited) = a["purposes"][&path].as_str() {
            yours.push((path, edited.to_string()));
        } else if !s(&f["purpose"]).is_empty() {
            claude.push((path, s(&f["purpose"]).to_string()));
        }
    }
    if !claude.is_empty() {
        store::set_purposes(dir, &claude, "claude");
    }
    if !yours.is_empty() {
        store::set_purposes(dir, &yours, "you");
    }
}

// ---------------------------------------------------------------- files

const SKIP_DIRS: &[&str] = &[
    ".git", "node_modules", "target", "dist", "build", "out", ".next", ".nuxt", ".svelte-kit", ".venv", "venv",
    "__pycache__", ".mypy_cache", ".pytest_cache", ".idea", ".vscode", ".cache", "coverage", ".turbo", ".gradle",
    "Pods", "DerivedData", ".terraform", "vendor",
];

fn list_files(dir: &str, touched: &BTreeMap<String, String>) -> Value {
    let mut paths = git_files(dir).unwrap_or_else(|| walk_files(dir));
    let truncated = paths.len() > MAX_FILES;
    paths.truncate(MAX_FILES);
    let map = store::load_filemap(dir);
    let mut described = 0;
    let files: Vec<Value> = paths
        .iter()
        .map(|p| {
            let mut f = json!({ "p": p });
            if let Some(e) = map.get(p) {
                f["d"] = e["purpose"].clone();
                f["by"] = e["by"].clone();
                described += 1;
            }
            if let Some(t) = touched.get(p) {
                f["t"] = json!(t);
            }
            f
        })
        .collect();
    json!({ "files": files, "truncated": truncated, "described": described })
}

fn git_files(dir: &str) -> Option<Vec<String>> {
    if !Path::new(dir).join(".git").exists() {
        return None;
    }
    let out = Command::new("git")
        .args(["-C", dir, "ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let mut paths: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .filter(|p| Path::new(dir).join(p).exists())
        .collect();
    paths.sort();
    paths.dedup();
    Some(paths)
}

fn walk_files(dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![Path::new(dir).to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    stack.push(e.path());
                }
            } else if ft.is_file() && name != ".DS_Store"
                && let Ok(rel) = e.path().strip_prefix(dir) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            if out.len() > MAX_FILES {
                break;
            }
        }
    }
    out.sort();
    out
}

fn read_file(dir: &str, rel: &str) -> Value {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() || rel_path.components().any(|c| !matches!(c, Component::Normal(_))) {
        return json!({ "error": "invalid path" });
    }
    let full = Path::new(dir).join(rel_path);
    let (Ok(root), Ok(canon)) = (std::fs::canonicalize(dir), std::fs::canonicalize(&full)) else {
        return json!({ "error": "not found" });
    };
    if !canon.starts_with(&root) {
        return json!({ "error": "outside project" });
    }
    let Ok(bytes) = std::fs::read(&canon) else { return json!({ "error": "cannot read" }) };
    let size = bytes.len();
    if bytes.iter().take(8000).any(|b| *b == 0) {
        return json!({ "binary": true, "size": size });
    }
    let limit = 256 * 1024;
    let text = String::from_utf8_lossy(&bytes[..size.min(limit)]).into_owned();
    json!({ "text": text, "size": size, "truncated": size > limit })
}
