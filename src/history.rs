//! Reads Claude Code's on-disk session history.
//!
//! Claude Code stores every conversation as JSONL at
//! `~/.claude/projects/<cwd with non-alphanumerics replaced by '-'>/<session-id>.jsonl`
//! (or under `$CLAUDE_CONFIG_DIR/projects`). Both the CLI and the Agent SDK
//! backends write there, so we can list past sessions for a folder, resume
//! them with `--resume <id>`, and replay their transcript into the UI.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::backend::SessionEvent;
use crate::backend::stream_json::{expand_home, translate};
use crate::session::{Entry, QuestionCard, tool_display};

#[derive(Clone, Debug)]
pub struct PastSession {
    pub id: String,
    pub title: String,
    pub last_prompt: Option<String>,
    pub git_branch: Option<String>,
    pub modified: SystemTime,
    pub messages: usize,
}

fn projects_root() -> Option<PathBuf> {
    let base = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => dirs::home_dir()?.join(".claude"),
    };
    Some(base.join("projects"))
}

/// Claude Code's folder naming: every non-alphanumeric character becomes '-'.
pub fn sanitize(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn resolve_cwd(cwd: &str) -> PathBuf {
    let p = expand_home(cwd.trim());
    std::fs::canonicalize(&p).unwrap_or(p)
}

fn project_dir(cwd: &str) -> Option<PathBuf> {
    let root = projects_root()?;
    let name = sanitize(&resolve_cwd(cwd).to_string_lossy());
    let exact = root.join(&name);
    if exact.is_dir() {
        return Some(exact);
    }
    // Very long paths get truncated (plus a hash suffix); match on the prefix.
    if name.len() > 200 {
        let prefix = &name[..200];
        return std::fs::read_dir(&root)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix)));
    }
    None
}

fn session_file(cwd: &str, id: &str) -> Option<PathBuf> {
    let file = project_dir(cwd)?.join(format!("{id}.jsonl"));
    file.is_file().then_some(file)
}

/// The text a person typed, or None for tool results / injected meta content.
fn typed_text(entry: &Value) -> Option<String> {
    if entry.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let content = entry.pointer("/message/content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let trimmed = text.trim();
    // Slash-command wrappers, reminders, etc. are XML-ish tags, not user prose.
    (!trimmed.is_empty() && !trimmed.starts_with('<')).then(|| trimmed.to_owned())
}

/// List past sessions for a working directory, newest first.
pub fn list(cwd: &str) -> Vec<PastSession> {
    let Some(dir) = project_dir(cwd) else { return Vec::new() };
    let Ok(read) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<PastSession> = read
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|e| scan(&e.path()))
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.modified));
    out
}

fn scan(path: &Path) -> Option<PastSession> {
    let id = path.file_stem()?.to_str()?.to_owned();
    let modified = path.metadata().and_then(|m| m.modified()).ok()?;
    let file = std::fs::File::open(path).ok()?;
    let (mut ai_title, mut custom_title, mut last_prompt, mut first_prompt, mut branch) =
        (None, None, None, None, None);
    let mut messages = 0;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        // Cheap substring checks first: session files can be many MB.
        let is_msg = line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"");
        let is_meta = line.contains("\"type\":\"ai-title\"")
            || line.contains("\"type\":\"custom-title\"")
            || line.contains("\"type\":\"last-prompt\"");
        if !is_msg && !is_meta {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        match v.get("type").and_then(Value::as_str) {
            Some("ai-title") => ai_title = v.get("aiTitle").and_then(Value::as_str).map(str::to_owned),
            Some("custom-title") => custom_title = v.get("customTitle").and_then(Value::as_str).map(str::to_owned),
            Some("last-prompt") => last_prompt = v.get("lastPrompt").and_then(Value::as_str).map(str::to_owned),
            Some("user" | "assistant") => {
                if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                messages += 1;
                if branch.is_none() {
                    branch = v.get("gitBranch").and_then(Value::as_str).filter(|b| !b.is_empty() && *b != "HEAD").map(str::to_owned);
                }
                if first_prompt.is_none() && v.get("type").and_then(Value::as_str) == Some("user") {
                    first_prompt = typed_text(&v);
                }
            }
            _ => {}
        }
    }
    if messages == 0 {
        return None;
    }
    let title = custom_title
        .or(ai_title)
        .or_else(|| first_prompt.clone())
        .unwrap_or_else(|| "Untitled session".into());
    Some(PastSession {
        id,
        title,
        last_prompt: last_prompt.or(first_prompt),
        git_branch: branch,
        modified,
        messages,
    })
}

/// Rebuild transcript entries (most recent `limit`) from a session file.
pub fn load_transcript(cwd: &str, id: &str, limit: usize) -> Vec<Entry> {
    let Some(path) = session_file(cwd, id) else { return Vec::new() };
    let Ok(file) = std::fs::File::open(path) else { return Vec::new() };
    let mut entries: Vec<Entry> = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if !(line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"")) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if v.get("type").and_then(Value::as_str) == Some("user")
            && let Some(text) = typed_text(&v)
        {
            entries.push(Entry::User(text));
            continue;
        }
        for ev in translate(&v) {
            // Claude Code's notices are about the live process, not the conversation.
            if !matches!(ev, SessionEvent::Notice(_)) {
                replay(&mut entries, ev);
            }
        }
    }
    let skip = entries.len().saturating_sub(limit);
    entries.drain(..skip);
    entries
}

/// Rebuilds transcript entries from replayed events (most recent `limit`).
#[cfg(test)]
pub fn entries_from_events(events: Vec<SessionEvent>, limit: usize) -> Vec<Entry> {
    timed_entries_from_events(events, limit).into_iter().map(|(_, e)| e).collect()
}

/// Like [`entries_from_events`], with when each entry happened (from `At` events; the
/// epoch when the history carries no times).
pub fn timed_entries_from_events(events: Vec<SessionEvent>, limit: usize) -> Vec<(SystemTime, Entry)> {
    let (mut entries, mut times) = (Vec::new(), Vec::new());
    let mut now = SystemTime::UNIX_EPOCH;
    for ev in events {
        if let SessionEvent::At(t) = ev {
            now = t;
            continue;
        }
        replay(&mut entries, ev);
        times.resize(entries.len(), now);
    }
    let skip = entries.len().saturating_sub(limit);
    times.into_iter().zip(entries).skip(skip).collect()
}

/// Adds one replayed event to a transcript, the way a live session would show it.
fn replay(entries: &mut Vec<Entry>, ev: SessionEvent) {
    match ev {
        SessionEvent::UserPrompt(t) => entries.push(Entry::User(t)),
        SessionEvent::AssistantText(t) => entries.push(Entry::Assistant(t)),
        SessionEvent::AssistantChunk(t) => match entries.last_mut() {
            Some(Entry::Assistant(reply)) => reply.push_str(&t),
            _ => entries.push(Entry::Assistant(t)),
        },
        SessionEvent::ToolUse { id, name, input } => {
            let (name, summary) = tool_display(&name, &input);
            entries.push(Entry::Tool { id, name, summary, result: None })
        }
        SessionEvent::ToolResult { id, is_error, text } => {
            if let Some(Entry::Tool { result, .. }) = entries
                .iter_mut()
                .rev()
                .find(|e| matches!(e, Entry::Tool { id: tid, .. } if *tid == id))
            {
                *result = Some((is_error, text));
            }
        }
        SessionEvent::Notice(t) => entries.push(Entry::Notice(t)),
        SessionEvent::Question(parked) => entries.push(Entry::Question(QuestionCard::new(parked))),
        SessionEvent::QuestionAnswered { parked, answer } => {
            let mut card = QuestionCard::new(parked);
            card.state = crate::session::CardState::Answered;
            card.answer = Some(answer);
            entries.push(Entry::Question(card));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_like_claude_code() {
        assert_eq!(sanitize("/home/sam/Projects/botabot"), "-home-sam-Projects-botabot");
        assert_eq!(sanitize("/tmp/claude-1000/-x_y.z"), "-tmp-claude-1000--x-y-z");
    }

    #[test]
    fn typed_text_skips_meta_and_tags() {
        let v: Value = serde_json::from_str(r#"{"type":"user","message":{"content":"<command-name>/x</command-name>"}}"#).unwrap();
        assert!(typed_text(&v).is_none());
        let v: Value = serde_json::from_str(r#"{"type":"user","message":{"content":[{"type":"text","text":"hello"}]}}"#).unwrap();
        assert_eq!(typed_text(&v).as_deref(), Some("hello"));
    }
}
