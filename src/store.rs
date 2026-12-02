//! Files steer keeps on disk.
//!
//! Per project, in `<project>/.decisions/`:
//!   log.md          human-readable decision log (Claude reads it too)
//!   decisions.jsonl one JSON record per decision or plan, for the dashboard
//!   filemap.json    one-line purpose for each file, and who wrote it
//!
//! Global, in `~/.steer/`:
//!   projects.json   projects the dashboard has seen

use crate::util;
use serde_json::{Map, Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn decisions_dir(project: &str) -> PathBuf {
    Path::new(project).join(".decisions")
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

pub fn load_filemap(project: &str) -> Map<String, Value> {
    fs::read(decisions_dir(project).join("filemap.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("files").and_then(|f| f.as_object()).cloned())
        .unwrap_or_default()
}

fn save_filemap(project: &str, files: &Map<String, Value>) {
    let doc = json!({ "version": 1, "files": files });
    let mut text = serde_json::to_string_pretty(&doc).unwrap_or_default();
    text.push('\n');
    let _ = write_atomic(&decisions_dir(project).join("filemap.json"), text.as_bytes());
}

/// Record purposes. `by` is "you" or "claude". Claude never overwrites the user's text.
/// Returns the paths whose user-written purpose was kept.
pub fn set_purposes(project: &str, items: &[(String, String)], by: &str) -> Vec<String> {
    let mut files = load_filemap(project);
    let mut kept = Vec::new();
    let today = util::date_string(util::now_ms());
    for (path, purpose) in items {
        let path = util::rel_path(project, path);
        let purpose = purpose.trim();
        if path.is_empty() {
            continue;
        }
        let existing_by = files.get(&path).and_then(|e| e["by"].as_str()).unwrap_or("");
        if by == "claude" && existing_by == "you" {
            kept.push(path);
            continue;
        }
        if purpose.is_empty() {
            files.remove(&path);
        } else {
            files.insert(path, json!({ "purpose": purpose, "by": by, "updated": today }));
        }
    }
    save_filemap(project, &files);
    kept
}

pub fn load_records(project: &str) -> Vec<Value> {
    fs::read_to_string(decisions_dir(project).join("decisions.jsonl"))
        .map(|t| t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

/// Next id like "D-007" (decisions) or "P-003" (plans).
pub fn next_id(project: &str, prefix: &str) -> String {
    let n = load_records(project)
        .iter()
        .filter(|r| r["id"].as_str().is_some_and(|id| id.starts_with(prefix)))
        .count();
    format!("{prefix}-{:03}", n + 1)
}

const LOG_HEADER: &str = "# Decision log\n\n\
Decisions made in this project through steer, oldest first. \
Claude reads this file before asking new questions, so edit it if something changed.\n";

pub fn append_record(project: &str, record: &Value, markdown: &str) {
    let dir = decisions_dir(project);
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let append = |name: &str, text: &str, header: Option<&str>| {
        let path = dir.join(name);
        let fresh = !path.exists();
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            if fresh
                && let Some(h) = header {
                    let _ = f.write_all(h.as_bytes());
                }
            let _ = f.write_all(text.as_bytes());
        }
    };
    append("decisions.jsonl", &format!("{record}\n"), None);
    append("log.md", markdown, Some(LOG_HEADER));
}

fn registry_path() -> PathBuf {
    util::home().join("projects.json")
}

pub fn load_registry() -> Vec<String> {
    fs::read(registry_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
        .unwrap_or_default()
}

pub fn save_registry(dirs: &[String]) {
    let _ = write_atomic(&registry_path(), Value::from(dirs.to_vec()).to_string().as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn purposes_and_records() {
        let tmp = std::env::temp_dir().join(format!("steer-test-{}", std::process::id()));
        let p = tmp.to_string_lossy().to_string();
        fs::create_dir_all(&tmp).unwrap();
        set_purposes(&p, &[("src/a.rs".into(), "Entry point".into())], "you");
        let kept = set_purposes(&p, &[("src/a.rs".into(), "Other".into()), ("b.rs".into(), "B".into())], "claude");
        assert_eq!(kept, vec!["src/a.rs".to_string()]);
        let map = load_filemap(&p);
        assert_eq!(map["src/a.rs"]["purpose"], "Entry point");
        assert_eq!(map["b.rs"]["by"], "claude");
        assert_eq!(next_id(&p, "D"), "D-001");
        append_record(&p, &json!({"id": "D-001"}), "## D-001\n");
        assert_eq!(next_id(&p, "D"), "D-002");
        assert_eq!(next_id(&p, "P"), "P-001");
        assert!(fs::read_to_string(tmp.join(".decisions/log.md")).unwrap().starts_with("# Decision log"));
        fs::remove_dir_all(&tmp).unwrap();
    }
}
