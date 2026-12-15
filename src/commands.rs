//! Slash commands: short forms that expand into a prompt for one agent.
//!
//! Built-in defaults cover the lab's agents; `commands.json` in Botabot's config folder adds
//! or replaces commands per agent:
//!
//! ```json
//! { "kagent/forge": [ { "name": "review", "usage": "<pr url>",
//!     "description": "Review a pull request",
//!     "prompt": "Review {args}: correctness first, then tests." } ] }
//! ```
//!
//! `{args}` is replaced by whatever follows the command. (Later the Botabot server can serve
//! each agent's commands from the cluster; people can't read Agent resources themselves.)

use std::collections::HashMap;

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct Command {
    pub name: String,
    #[serde(default)]
    pub usage: String,
    #[serde(default)]
    pub description: String,
    pub prompt: String,
}

impl Command {
    fn new(name: &str, usage: &str, description: &str, prompt: &str) -> Self {
        Self { name: name.into(), usage: usage.into(), description: description.into(), prompt: prompt.into() }
    }

    /// The prompt with `{args}` filled in.
    pub fn expand(&self, args: &str) -> String {
        self.prompt.replace("{args}", args.trim())
    }
}

/// Commands for `agent` (namespace/name): the user's file first, then the defaults.
pub fn for_agent(agent: &str) -> Vec<Command> {
    let mut commands = user_commands().remove(agent).unwrap_or_default();
    for d in defaults(agent) {
        if !commands.iter().any(|c| c.name == d.name) {
            commands.push(d);
        }
    }
    commands
}

fn defaults(agent: &str) -> Vec<Command> {
    match agent.rsplit('/').next().unwrap_or(agent) {
        "forge" => vec![
            Command::new(
                "clone",
                "<org>/<repo>",
                "Clone a GitHub repository into the workspace",
                "Clone https://github.com/{args} into /data/workspace (through the git gateway), then \
                 tell me the default branch, the last commit on it, and the top-level files.",
            ),
            Command::new(
                "status",
                "",
                "What's in the workspace and what changed",
                "Summarize /data/workspace: each repository, its branch, and uncommitted changes.",
            ),
        ],
        "k8s-helper" => vec![Command::new(
            "kubectx",
            "<namespace>",
            "Work in one namespace from now on",
            "From now on in this conversation, work in the Kubernetes namespace {args} unless I say \
             otherwise. Confirm it exists and list what runs in it.",
        )],
        _ => Vec::new(),
    }
}

fn user_commands() -> HashMap<String, Vec<Command>> {
    let Some(path) = dirs::config_dir().map(|d| d.join("botabot").join("commands.json")) else {
        return HashMap::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else { return HashMap::new() };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        log::warn!("{} isn't valid: {e}", path.display());
        HashMap::new()
    })
}

/// What a line typed in the composer means for a conversation of `members` (namespace/name).
#[derive(Debug, PartialEq)]
pub enum Parsed {
    /// Send `text` to member `to` (an index), or to the current one when None.
    Send { to: Option<usize>, text: String },
    /// `/add <agent>`: add an agent to the conversation (empty: show the choices).
    Add(String),
    /// `/schedule <prompt>`: set up a scheduled run with member `to` (or the current one).
    Schedule { to: Option<usize>, prompt: String },
    /// A slash command nobody here has.
    Unknown(String),
}

/// Reads `@agent` (which member) and `/command args` (expanded for that member, or for the
/// first member that has the command).
pub fn parse(line: &str, members: &[String], current: usize) -> Parsed {
    let short = |a: &str| a.rsplit('/').next().unwrap_or(a).to_owned();
    let mut rest = line.trim();
    let mut to = None;
    if let Some(after) = rest.strip_prefix('@') {
        let (who, tail) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
        if let Some(ix) = members.iter().position(|m| short(m) == who || m == who) {
            to = Some(ix);
            rest = tail.trim_start();
        }
    }
    let Some(command) = rest.strip_prefix('/') else {
        return Parsed::Send { to, text: rest.to_owned() };
    };
    let (name, args) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
    match name {
        "add" => return Parsed::Add(args.trim().to_owned()),
        "schedule" => return Parsed::Schedule { to, prompt: args.trim().to_owned() },
        _ => {}
    }
    // The addressed member, else the current one, else anyone in the conversation who has it.
    let order: Vec<usize> = to.into_iter().chain([current]).chain(0..members.len()).collect();
    for ix in order {
        if let Some(c) = members.get(ix).and_then(|m| for_agent(m).into_iter().find(|c| c.name == name)) {
            return Parsed::Send { to: Some(ix), text: c.expand(args) };
        }
    }
    Parsed::Unknown(name.to_owned())
}

/// One line of the list shown while typing a slash command.
pub struct Hint {
    /// What to put in the composer when it's picked, e.g. `/clone `.
    pub insert: String,
    /// `/clone <org>/<repo>`
    pub usage: String,
    pub description: String,
    /// The agent it goes to (short name), when there's more than one.
    pub agent: Option<String>,
}

/// What fits what's typed so far, for these members (namespace/name) when kagent offers the
/// `available` agents:
/// - `@`, `@co`: agents to talk to; ones not in the conversation yet are added when picked.
/// - `/add `, `/add k8`: agents to bring in.
/// - `/`, `/cl`, `@forge /`: commands.
pub fn hints(line: &str, members: &[String], available: &[String]) -> Vec<Hint> {
    let short = |a: &str| a.rsplit('/').next().unwrap_or(a).to_owned();
    let line = line.trim_start();
    let outsiders = || available.iter().filter(|a| !members.contains(a));
    let fits = |agent: &str, typed: &str| {
        let typed = typed.to_lowercase();
        short(agent).to_lowercase().starts_with(&typed) || agent.to_lowercase().starts_with(&typed)
    };
    if let Some(typed) = line.strip_prefix('@')
        && !typed.contains(char::is_whitespace)
    {
        let mut out: Vec<Hint> = members
            .iter()
            .filter(|m| fits(m, typed))
            .map(|m| Hint {
                insert: format!("@{} ", short(m)),
                usage: format!("@{}", short(m)),
                description: format!("Talk to {}", crate::agents::human_agent(m)),
                agent: None,
            })
            .collect();
        out.extend(outsiders().filter(|a| fits(a, typed)).map(|a| Hint {
            insert: format!("/add {a}"),
            usage: format!("@{}", short(a)),
            description: format!("Bring {} into this conversation", crate::agents::human_agent(a)),
            agent: Some("add".into()),
        }));
        return out;
    }
    if let Some(typed) = line.strip_prefix("/add ") {
        let typed = typed.trim();
        return outsiders()
            .filter(|a| fits(a, typed))
            .map(|a| Hint {
                insert: format!("/add {a}"),
                usage: a.clone(),
                description: format!("Bring {} into this conversation", crate::agents::human_agent(a)),
                agent: None,
            })
            .collect();
    }
    let mut rest = line;
    let mut prefix = String::new();
    let mut only = None;
    if let Some(after) = rest.strip_prefix('@') {
        let Some((who, tail)) = after.split_once(char::is_whitespace) else { return Vec::new() };
        only = members.iter().position(|m| short(m) == who || m == who);
        prefix = format!("@{who} ");
        rest = tail.trim_start();
    }
    let Some(typed) = rest.strip_prefix('/') else { return Vec::new() };
    if typed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let several = members.len() > 1;
    let mut out = Vec::new();
    for (ix, member) in members.iter().enumerate() {
        if only.is_some_and(|o| o != ix) {
            continue;
        }
        for c in for_agent(member) {
            if c.name.starts_with(typed) && !out.iter().any(|h: &Hint| h.usage.starts_with(&format!("/{} ", c.name))) {
                out.push(Hint {
                    insert: format!("{prefix}/{} ", c.name),
                    usage: format!("/{} {}", c.name, c.usage).trim_end().to_owned(),
                    description: c.description,
                    agent: several.then(|| short(member)),
                });
            }
        }
    }
    for (name, usage, description) in [
        ("add", "/add <namespace/agent>", "Bring another agent into this conversation"),
        ("schedule", "/schedule <prompt>", "Send a prompt on a schedule (opens Schedules)"),
    ] {
        if name.starts_with(typed) {
            out.push(Hint { insert: format!("{prefix}/{name} "), usage: usage.into(), description: description.into(), agent: None });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mentions_and_commands() {
        let m = vec!["kagent/forge".to_owned(), "kagent/k8s-helper".to_owned()];
        assert_eq!(parse("hello", &m, 1), Parsed::Send { to: None, text: "hello".into() });
        assert_eq!(parse("@forge fix it", &m, 1), Parsed::Send { to: Some(0), text: "fix it".into() });
        assert_eq!(parse("@nobody hi", &m, 0), Parsed::Send { to: None, text: "@nobody hi".into() });
        // A command goes to the member that has it, even if another is current.
        match parse("/clone elevatdTraining/adaptabot", &m, 1) {
            Parsed::Send { to: Some(0), text } => assert!(text.contains("https://github.com/elevatdTraining/adaptabot")),
            other => panic!("{other:?}"),
        }
        assert_eq!(parse("/add kagent/k8s-helper", &m, 0), Parsed::Add("kagent/k8s-helper".into()));
        assert_eq!(parse("/nope", &m, 0), Parsed::Unknown("nope".into()));
        assert_eq!(parse("@forge /schedule check CI", &m, 1), Parsed::Schedule { to: Some(0), prompt: "check CI".into() });
        let none: [String; 0] = [];
        let h = hints("/", &m, &none);
        assert!(h.iter().any(|h| h.usage == "/clone <org>/<repo>" && h.agent.as_deref() == Some("forge")));
        assert!(h.iter().any(|h| h.usage.starts_with("/kubectx")));
        assert_eq!(hints("@forge /k", &m, &none).len(), 0);
        assert_eq!(hints("/clone x", &m, &none).len(), 0);

        // Agents: members to talk to, others to bring in.
        let all = vec!["kagent/forge".to_owned(), "kagent/k8s-helper".to_owned(), "kagent/whoami".to_owned()];
        let one = vec!["kagent/forge".to_owned()];
        let at: Vec<String> = hints("@", &one, &all).into_iter().map(|h| h.insert).collect();
        assert_eq!(at, ["@forge ", "/add kagent/k8s-helper", "/add kagent/whoami"]);
        assert_eq!(hints("@K8", &one, &all)[0].insert, "/add kagent/k8s-helper");
        assert!(hints("@forge hi", &one, &all).is_empty());
        let add: Vec<String> = hints("/add who", &one, &all).into_iter().map(|h| h.insert).collect();
        assert_eq!(add, ["/add kagent/whoami"]);
        assert_eq!(hints("/add ", &one, &all).len(), 2);
    }
}
