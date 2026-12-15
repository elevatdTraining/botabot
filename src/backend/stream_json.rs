//! The Claude Code "stream-json" transport.
//!
//! This is the same wire protocol the official Agent SDKs use to drive the CLI:
//! newline-delimited JSON on stdin/stdout, plus `control_request` /
//! `control_response` messages for out-of-band things like permission prompts
//! and interrupts. Both the direct-CLI backend and the Node SDK sidecar speak
//! it, so one driver handles both.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, anyhow};
use serde_json::{Value, json};

use super::{SessionCommand, SessionConfig, SessionEvent, SessionHandle};

pub fn spawn_cli(config: &SessionConfig) -> anyhow::Result<SessionHandle> {
    let bin = std::env::var("BOTABOT_CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
    let mut cmd = Command::new(&bin);
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        // Route permission prompts back to us as `can_use_tool` control requests.
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        config.permission_mode.as_cli(),
    ]);
    if !config.model.trim().is_empty() {
        cmd.args(["--model", config.model.trim()]);
    }
    if let Some(id) = config.resume.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--resume", id]);
    }
    if !config.name.trim().is_empty() {
        cmd.args(["--name", config.name.trim()]);
    }
    apply_cwd(&mut cmd, config)?;
    drive(cmd, &bin, true)
}

pub fn spawn_sdk_bridge(config: &SessionConfig) -> anyhow::Result<SessionHandle> {
    let node = std::env::var("BOTABOT_NODE").unwrap_or_else(|_| "node".into());
    let script = find_sdk_bridge().ok_or_else(|| {
        anyhow!(
            "could not find sidecar/sdk-bridge.mjs; set BOTABOT_SDK_BRIDGE or run `npm install` in sidecar/"
        )
    })?;
    let mut cmd = Command::new(&node);
    cmd.arg(&script);
    cmd.env("BOTABOT_CONFIG", serde_json::to_string(config)?);
    apply_cwd(&mut cmd, config)?;
    // The bridge runs the SDK's `query()` itself, so no initialize handshake from us.
    drive(cmd, &node, false)
}

fn apply_cwd(cmd: &mut Command, config: &SessionConfig) -> anyhow::Result<()> {
    let cwd = expand_home(config.cwd.trim());
    if !cwd.as_os_str().is_empty() {
        if !cwd.is_dir() {
            return Err(anyhow!("working directory does not exist: {}", cwd.display()));
        }
        cmd.current_dir(cwd);
    }
    Ok(())
}

pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest.trim_start_matches(['/', '\\']));
    }
    PathBuf::from(path)
}

fn find_sdk_bridge() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(p) = std::env::var("BOTABOT_SDK_BRIDGE") {
        candidates.push(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("sidecar/sdk-bridge.mjs"));
        candidates.push(dir.join("../share/botabot/sidecar/sdk-bridge.mjs"));
    }
    candidates.push(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/sidecar/sdk-bridge.mjs")));
    candidates.into_iter().find(|p| p.is_file())
}

fn drive(mut cmd: Command, program: &str, handshake: bool) -> anyhow::Result<SessionHandle> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start `{program}`"))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let child: Arc<Mutex<Child>> = Arc::new(Mutex::new(child));

    let (cmd_tx, cmd_rx) = async_channel::unbounded::<SessionCommand>();
    let (ev_tx, ev_rx) = async_channel::unbounded::<SessionEvent>();

    if handshake {
        write_line(
            &mut stdin,
            &json!({"type":"control_request","request_id": new_id(),"request":{"subtype":"initialize"}}),
        )?;
    }

    // stdout -> events
    {
        let ev_tx = ev_tx.clone();
        let child = child.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&line) {
                    Ok(msg) => {
                        for ev in translate(&msg) {
                            let _ = ev_tx.send_blocking(ev);
                        }
                    }
                    Err(_) => {
                        let _ = ev_tx.send_blocking(SessionEvent::Stderr(line));
                    }
                }
            }
            let code = child.lock().ok().and_then(|mut c| c.wait().ok()).and_then(|s| s.code());
            let _ = ev_tx.send_blocking(SessionEvent::Exited(code));
        });
    }

    // stderr -> events
    {
        let ev_tx = ev_tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    let _ = ev_tx.send_blocking(SessionEvent::Stderr(line));
                }
            }
        });
    }

    // commands -> stdin
    std::thread::spawn(move || {
        let mut stdin = Some(stdin);
        while let Ok(command) = cmd_rx.recv_blocking() {
            let msg = match command {
                SessionCommand::Prompt(text) => json!({
                    "type": "user",
                    "message": {"role": "user", "content": text},
                    "parent_tool_use_id": null,
                }),
                SessionCommand::Permission { request_id, allow, input } => {
                    let response = if allow {
                        json!({"behavior": "allow", "updatedInput": input})
                    } else {
                        json!({"behavior": "deny", "message": "The user denied this tool call from Botabot."})
                    };
                    json!({
                        "type": "control_response",
                        "response": {"subtype": "success", "request_id": request_id, "response": response},
                    })
                }
                SessionCommand::Interrupt => json!({
                    "type": "control_request",
                    "request_id": new_id(),
                    "request": {"subtype": "interrupt"},
                }),
                // Only kagent parks a task on a question.
                SessionCommand::Answer { .. } | SessionCommand::CancelQuestion { .. } | SessionCommand::ForgetQuestions => continue,
                SessionCommand::Stop => {
                    // Closing stdin asks the CLI to finish; kill makes sure it does.
                    stdin.take();
                    if let Ok(mut c) = child.try_lock() {
                        let _ = c.kill();
                    }
                    break;
                }
            };
            if let Some(w) = stdin.as_mut()
                && write_line(w, &msg).is_err()
            {
                break;
            }
        }
    });

    Ok(SessionHandle {
        commands: cmd_tx,
        events: ev_rx,
    })
}

fn write_line(w: &mut impl Write, value: &Value) -> std::io::Result<()> {
    let mut s = serde_json::to_string(value).expect("serializable");
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Flatten a tool_result `content` (string or array of blocks) to text.
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => str_of(b, "text"),
                Some(other) => Some(format!("[{other}]")),
                None => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Map one stream-json message to zero or more UI events.
pub fn translate(msg: &Value) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    match msg.get("type").and_then(Value::as_str).unwrap_or_default() {
        "system" => match msg.get("subtype").and_then(Value::as_str).unwrap_or_default() {
            "init" => out.push(SessionEvent::Started {
                session_id: str_of(msg, "session_id"),
                model: str_of(msg, "model"),
            }),
            "permission_denied" => {
                if let Some(m) = str_of(msg, "message") {
                    out.push(SessionEvent::Notice(m));
                }
            }
            "compact_boundary" => out.push(SessionEvent::Notice("Conversation compacted".into())),
            "bridge_error" | "error" => {
                if let Some(m) = str_of(msg, "message") {
                    out.push(SessionEvent::Stderr(m));
                }
            }
            _ => {}
        },
        "assistant" => {
            let blocks = msg.pointer("/message/content").and_then(Value::as_array);
            for block in blocks.into_iter().flatten() {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = str_of(block, "text").filter(|t| !t.trim().is_empty()) {
                            out.push(SessionEvent::AssistantText(t));
                        }
                    }
                    Some("tool_use") => out.push(SessionEvent::ToolUse {
                        id: str_of(block, "id").unwrap_or_default(),
                        name: str_of(block, "name").unwrap_or_default(),
                        input: block.get("input").cloned().unwrap_or(Value::Null),
                    }),
                    _ => {}
                }
            }
        }
        "user" => {
            let blocks = msg.pointer("/message/content").and_then(Value::as_array);
            for block in blocks.into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                    out.push(SessionEvent::ToolResult {
                        id: str_of(block, "tool_use_id").unwrap_or_default(),
                        is_error: block.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                        text: content_text(block.get("content").unwrap_or(&Value::Null)),
                    });
                }
            }
        }
        "control_request" => {
            let request = msg.get("request").cloned().unwrap_or(Value::Null);
            if request.get("subtype").and_then(Value::as_str) == Some("can_use_tool") {
                out.push(SessionEvent::PermissionRequest {
                    request_id: str_of(msg, "request_id").unwrap_or_default(),
                    tool_name: str_of(&request, "tool_name").unwrap_or_default(),
                    input: request.get("input").cloned().unwrap_or(Value::Null),
                    description: str_of(&request, "description"),
                });
            }
        }
        "result" => {
            if let Some(id) = str_of(msg, "session_id") {
                out.push(SessionEvent::SessionId(id));
            }
            out.push(SessionEvent::TurnFinished {
                is_error: msg.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                cost_usd: msg.get("total_cost_usd").and_then(Value::as_f64),
                duration_ms: msg.get("duration_ms").and_then(Value::as_u64),
            });
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_permission_request() {
        let msg: Value = serde_json::from_str(r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"/x"},"description":"x"}}"#).unwrap();
        let evs = translate(&msg);
        assert!(matches!(&evs[..], [SessionEvent::PermissionRequest { tool_name, .. }] if tool_name == "Write"));
    }

    #[test]
    fn translates_assistant_blocks_and_result() {
        let msg: Value = serde_json::from_str(r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":""},{"type":"text","text":"hi"},{"type":"tool_use","id":"t","name":"Bash","input":{"command":"ls"}}]}}"#).unwrap();
        assert_eq!(translate(&msg).len(), 2);
        let msg: Value = serde_json::from_str(r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s","total_cost_usd":0.01}"#).unwrap();
        assert!(matches!(translate(&msg)[1], SessionEvent::TurnFinished { cost_usd: Some(_), .. }));
    }
}
