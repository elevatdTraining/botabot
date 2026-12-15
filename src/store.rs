//! Persists the fleet (session configs + resumable ids) between launches.
use std::path::PathBuf;

use crate::backend::SessionConfig;

fn path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("BOTABOT_FLEET_FILE") {
        return Some(PathBuf::from(p));
    }
    Some(dirs::config_dir()?.join("botabot").join("fleet.json"))
}

pub fn load() -> Vec<SessionConfig> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(configs: &[SessionConfig]) {
    let Some(p) = path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match serde_json::to_string_pretty(configs) {
        Ok(json) => {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
        Err(e) => log::warn!("could not serialize fleet: {e}"),
    }
}

/// App-wide preferences, kept next to the fleet in `settings.json`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: crate::theme::Appearance,
    /// The Botabot server to sign in to, e.g. https://botabot.example.org.
    pub server_url: Option<String>,
    /// New conversations start with the coding agent, worked with directly. Off: they start with
    /// the everyday assistant, which hands coding work to the coder and reports back.
    pub claude_code_mode: bool,
    /// Developer setting: pickers also offer the lab's probe and test agents (see `agents`).
    pub show_test_agents: bool,
}

/// The kagent controller the fleet used most recently, if any.
pub fn last_kagent_url(configs: &[SessionConfig]) -> Option<String> {
    configs.iter().rev().map(|c| c.kagent_url.trim()).find(|u| !u.is_empty()).map(str::to_owned)
}

/// The agent a new conversation starts with.
pub fn default_agent(claude_code_mode: bool) -> &'static str {
    if claude_code_mode { "kagent/coder" } else { "kagent/assistant" }
}

fn settings_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("BOTABOT_SETTINGS_FILE") {
        return Some(PathBuf::from(p));
    }
    Some(dirs::config_dir()?.join("botabot").join("settings.json"))
}

pub fn load_settings() -> Settings {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_settings(settings: &Settings) {
    let Some(p) = settings_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match serde_json::to_string_pretty(settings) {
        Ok(json) => {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
        Err(e) => log::warn!("could not serialize settings: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_load_with_claude_code_mode_off() {
        let s: Settings = serde_json::from_str(r#"{"appearance":"system","server_url":null}"#).unwrap();
        assert!(!s.claude_code_mode);
        assert!(!s.show_test_agents, "test agents stay hidden unless turned on");
    }

    #[test]
    fn last_kagent_url_is_the_most_recent_nonempty() {
        let cfg = |u: &str| SessionConfig { kagent_url: u.into(), ..Default::default() };
        assert_eq!(last_kagent_url(&[cfg("http://a:8083"), cfg(""), cfg(" http://b:8083 "), cfg("")]), Some("http://b:8083".to_owned()));
        assert_eq!(last_kagent_url(&[cfg("")]), None);
    }

    #[test]
    fn default_agent_follows_mode() {
        assert_eq!(default_agent(false), "kagent/assistant");
        assert_eq!(default_agent(true), "kagent/coder");
    }
}
