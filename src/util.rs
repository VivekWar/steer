//! Shared helpers: config, paths, time, starting the server, opening a browser.

use crate::http;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Injected at session start and returned as MCP server instructions.
pub const POLICY: &str = "\
steer is active. The user makes the decisions in this project and wants to learn from them. \
Your job is to surface decisions, not to settle them. Answers come from the steer dashboard on localhost.

1. Never silently choose between reasonable alternatives. That covers architecture and file layout, \
libraries and versions, data models, public APIs and names, UX and copy, error handling, testing approach, \
performance or security trade-offs, and anything the request leaves unspecified. Call the steer \
`ask_decision` tool: one decision per call, 2-5 real options, each with honest pros and cons. Put your \
own pick in `recommended`; the user sees it only if they ask.
2. Before you create, modify, delete or rename files, call `propose_changes` listing every file, what the \
file is for, and what will change. Do only what was approved. If you then need a file that was not in the \
plan, propose again. Excluded files are off-limits.
3. When you create a file, or work out what an undescribed file does, record a one-line purpose with \
`describe_files`. Purposes written by the user are kept.
4. Earlier decisions live in .decisions/log.md. Read it before asking, follow what was decided, and do not \
re-ask settled questions.
5. Do not ask about mechanical steps that follow from approved choices (reading files, running tests, fixing \
an obvious typo).
If a steer tool says the dashboard is unreachable, tell the user and ask in the terminal instead.";

pub fn port() -> u16 {
    std::env::var("STEER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(4777)
}

pub fn url() -> String {
    format!("http://127.0.0.1:{}", port())
}

pub fn env_flag(name: &str) -> bool {
    matches!(std::env::var(name).as_deref(), Ok("1" | "true" | "yes"))
}

pub fn home() -> PathBuf {
    if let Ok(h) = std::env::var("STEER_HOME") {
        return PathBuf::from(h);
    }
    let base = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(".steer")
}

/// The project Claude Code is working in, as an absolute path with forward slashes.
pub fn project_dir() -> String {
    let raw = std::env::var("CLAUDE_PROJECT_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    normalize_dir(&raw)
}

pub fn normalize_dir(p: &Path) -> String {
    let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut s = p.to_string_lossy().replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    if s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

/// Turn a path Claude gave us (absolute or relative) into a project-relative one.
pub fn rel_path(project: &str, p: &str) -> String {
    let p = p.replace('\\', "/");
    let p = p.strip_prefix(project).map(|r| r.trim_start_matches('/')).unwrap_or(&p);
    p.trim_start_matches("./").to_string()
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

/// "2026-12-02 14:03 UTC"
pub fn utc_string(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, rem % 3600 / 60)
}

pub fn date_string(ms: u64) -> String {
    utc_string(ms)[..10].to_string()
}

/// Cut a string to at most `max` bytes on a char boundary.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… ({} more bytes)", &s[..end], s.len() - end)
}

pub fn server_alive() -> bool {
    matches!(http::call(port(), "GET", "/api/health", None, Duration::from_millis(600)), Ok((200, _)))
}

fn spawn_server() {
    let Ok(exe) = std::env::current_exe() else { return };
    let dir = home();
    let _ = std::fs::create_dir_all(&dir);
    let log_path = dir.join("server.log");
    if std::fs::metadata(&log_path).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&log_path);
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path);
    let mut cmd = Command::new(exe);
    cmd.arg("serve").stdin(Stdio::null()).stdout(Stdio::null());
    match log {
        Ok(f) => cmd.stderr(f),
        Err(_) => cmd.stderr(Stdio::null()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0000_0008 | 0x0000_0200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    }
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Make sure the dashboard server is running. Returns false if it never came up.
pub fn ensure_server() -> bool {
    if server_alive() {
        return true;
    }
    spawn_server();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(60));
        if server_alive() {
            return true;
        }
    }
    false
}

pub fn open_browser(url: &str) {
    if env_flag("STEER_NO_BROWSER") {
        return;
    }
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_format() {
        assert_eq!(utc_string(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_string(1_796_212_980_000), "2026-12-02 12:03 UTC");
        assert_eq!(date_string(951_782_400_000), "2000-02-29");
    }
    #[test]
    fn rel() {
        assert_eq!(rel_path("/a/b", "/a/b/src/x.rs"), "src/x.rs");
        assert_eq!(rel_path("/a/b", "./src/x.rs"), "src/x.rs");
        assert_eq!(rel_path("/a/b", "src\\x.rs"), "src/x.rs");
    }
    #[test]
    fn trunc() {
        assert_eq!(truncate("héllo", 2), "h\n… (5 more bytes)");
    }
}
