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
    let configs: Vec<SessionConfig> =
        path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    one_pinned(configs.into_iter().map(retire).collect())
}

/// The pinned conversation's agent: the person's everyday assistant.
pub const PINNED_AGENT: &str = "kagent/assistant";

/// The pinned conversation's name until the person's ember is known.
pub const PINNED_NAME: &str = "Assistant";

/// A new pinned conversation: the person's assistant on `kagent_url`, as them, like any other.
/// Its kagent session id is kept in `resume` once kagent gives one, so it's the same session
/// next launch.
pub fn pinned_config(kagent_url: &str, cwd: &str, owner: Option<&str>) -> SessionConfig {
    SessionConfig {
        name: PINNED_NAME.to_owned(),
        backend: crate::backend::BackendKind::Kagent,
        cwd: cwd.to_owned(),
        kagent_url: kagent_url.trim().to_owned(),
        kagent_agent: PINNED_AGENT.to_owned(),
        // Named after the ember, never by namer.
        manual_name: true,
        pinned: true,
        owner: owner.map(str::to_owned),
        ..Default::default()
    }
}

/// Whose pinned conversation shows: `None`, nobody's (sign-in is set up and no one is signed in);
/// `Some(None)`, the only one (sign-in isn't set up); `Some(Some(oid))`, that account's.
pub type PinnedOwner<'a> = Option<Option<&'a str>>;

/// `config` is `owner`'s pinned conversation (never a demo's).
pub fn is_pinned_for(config: &SessionConfig, owner: PinnedOwner) -> bool {
    config.pinned && !config.demo && owner == Some(config.owner.as_deref())
}

/// Another account's pinned conversation (or any, while no one is signed in): kept in fleet.json
/// for when they're back, but never listed, loaded or shown.
pub fn is_hidden(config: &SessionConfig, owner: PinnedOwner) -> bool {
    config.pinned && !config.demo && !is_pinned_for(config, owner)
}

/// Which of `configs` is `owner`'s pinned conversation.
pub fn pinned_for<'a>(configs: impl IntoIterator<Item = &'a SessionConfig>, owner: PinnedOwner) -> Option<usize> {
    configs.into_iter().position(|c| is_pinned_for(c, owner))
}

/// At most one conversation is pinned per account: the first saved one. Any other (a hand-edited
/// file) is an ordinary conversation again.
fn one_pinned(mut configs: Vec<SessionConfig>) -> Vec<SessionConfig> {
    let mut seen: std::collections::HashSet<Option<String>> = Default::default();
    for c in &mut configs {
        if c.pinned && (seen.contains(&c.owner) || c.read_only || c.conversation.is_some()) {
            c.pinned = false;
        }
        if c.pinned {
            seen.insert(c.owner.clone());
        }
    }
    configs
}

/// A saved conversation with a renamed agent's old name (kagent/coder, now kagent/forge) opens
/// read-only: kagent still serves its turns, but the old agent no longer answers.
fn retire(mut config: SessionConfig) -> SessionConfig {
    if crate::agents::is_retired(&config.kagent_agent) {
        config.read_only = true;
    }
    config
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
    /// the everyday assistant, which hands coding work to Forge and reports back.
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
    if claude_code_mode { crate::agents::FORGE } else { "kagent/assistant" }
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

    /// A saved conversation with kagent/coder (renamed kagent/forge) reopens read-only, with the
    /// agent it was with, so its turns still load; others are as saved.
    #[test]
    fn old_coder_conversations_reopen_read_only() {
        let saved = |agent: &str| SessionConfig { kagent_agent: agent.into(), resume: Some("c".into()), ..Default::default() };
        let old = retire(saved("kagent/coder"));
        assert!(old.read_only);
        assert_eq!((old.kagent_agent.as_str(), old.resume.as_deref()), ("kagent/coder", Some("c")));
        assert!(!retire(saved("kagent/forge")).read_only);
        assert!(!retire(saved("kagent/assistant")).read_only);
    }

    #[test]
    fn only_one_conversation_is_pinned() {
        let pinned = |resume: &str| SessionConfig { pinned: true, resume: Some(resume.into()), ..Default::default() };
        let got = one_pinned(vec![SessionConfig::default(), pinned("a"), pinned("b")]);
        assert_eq!(got.iter().map(|c| c.pinned).collect::<Vec<_>>(), vec![false, true, false]);
        // A pinned conversation keeps its session ids through a save and a load.
        let mut c = pinned_config(" http://k:8083 ", "/tmp", Some("oid-a"));
        c.resume = Some("ctx-2".into());
        c.earlier = vec!["ctx-1".into()];
        let back: SessionConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(back.pinned && back.manual_name);
        assert_eq!(back.owner.as_deref(), Some("oid-a"));
        assert_eq!((back.resume.as_deref(), back.earlier.as_slice()), (Some("ctx-2"), &["ctx-1".to_owned()][..]));
        assert_eq!((back.kagent_agent.as_str(), back.kagent_url.as_str(), back.name.as_str()), ("kagent/assistant", "http://k:8083", "Assistant"));
        // Older files have neither field.
        let old: SessionConfig = serde_json::from_str(r#"{"name":"x","backend":"Kagent","cwd":"","model":"","permission_mode":"Default","resume":null}"#).unwrap();
        assert!(!old.pinned && old.earlier.is_empty());
    }

    #[test]
    fn pinned_conversation_is_per_account() {
        let mine = |oid: Option<&str>, resume: &str| SessionConfig { resume: Some(resume.into()), ..pinned_config("http://k", "", oid) };
        let ordinary = SessionConfig { name: "trip".into(), ..Default::default() };
        let configs = one_pinned(vec![ordinary.clone(), mine(Some("a"), "ctx-a"), mine(Some("b"), "ctx-b"), mine(Some("a"), "ctx-a2")]);
        // One each: A's second is an ordinary conversation again; B keeps theirs.
        assert_eq!(configs.iter().map(|c| c.pinned).collect::<Vec<_>>(), vec![false, true, true, false]);
        // Each account sees its own, never the other's.
        assert_eq!(pinned_for(&configs, Some(Some("a"))), Some(1));
        assert_eq!(pinned_for(&configs, Some(Some("b"))), Some(2));
        assert!(is_hidden(&configs[2], Some(Some("a"))) && is_hidden(&configs[1], Some(Some("b"))));
        // Someone new has none yet (one is made for them); A's and B's stay hidden.
        assert_eq!(pinned_for(&configs, Some(Some("c"))), None);
        assert!(configs.iter().filter(|c| is_hidden(c, Some(Some("c")))).count() == 2);
        // Signed out: nobody's shows.
        assert_eq!(pinned_for(&configs, None), None);
        assert!(is_hidden(&configs[1], None) && is_hidden(&configs[2], None));
        // Ordinary conversations are never hidden; without sign-in set up, the ownerless one shows.
        assert!(!is_hidden(&ordinary, None) && !is_hidden(&ordinary, Some(Some("a"))));
        let local = [mine(None, "ctx")];
        assert_eq!(pinned_for(&local, Some(None)), Some(0));
        assert_eq!(pinned_for(&local, Some(Some("a"))), None);
        // A demo is never anyone's pinned conversation.
        let demo = SessionConfig { demo: true, ..mine(Some("a"), "demo") };
        assert!(!is_pinned_for(&demo, Some(Some("a"))) && !is_hidden(&demo, None));
    }

    #[test]
    fn default_agent_follows_mode() {
        assert_eq!(default_agent(false), "kagent/assistant");
        assert_eq!(default_agent(true), "kagent/forge");
    }
}
