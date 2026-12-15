//! Agents as the person sees them: in human words (`kagent/mail` → "Mail"), and without the lab's
//! probe and test agents unless the developer setting "Show test agents" is on.

/// Whether `agent` (`namespace/name`) is one of the lab's probes or test agents: `probe` (the
/// isolation probe), any `*-probe`, and `k8s-helper` (a demo agent on its way out).
pub fn is_test_agent(agent: &str) -> bool {
    let name = agent.trim().rsplit('/').next().unwrap_or_default();
    name == "probe" || name.ends_with("-probe") || name == "k8s-helper"
}

/// The agents a picker offers, in kagent's order: all of them when `show_test`, else without the
/// probes and test agents.
pub fn visible_agents(all: &[String], show_test: bool) -> Vec<String> {
    all.iter().filter(|a| show_test || !is_test_agent(a)).cloned().collect()
}

/// The coding agent (`lab/cluster/forge.yaml`), the assistant's delegate for code and data work.
pub const FORGE: &str = "kagent/forge";

/// Agents renamed in the lab, (old, new). kagent keeps a removed agent's conversations and still
/// serves their turns, so an old name's conversations stay readable (read-only: the old agent no
/// longer answers), shown under the new name.
const RENAMED: &[(&str, &str)] = &[("kagent/coder", FORGE)];

/// The agent's current name: a renamed agent's new one, else `agent` as given (trimmed).
pub fn current_agent(agent: &str) -> &str {
    let agent = agent.trim();
    RENAMED.iter().find(|(old, _)| *old == agent).map_or(agent, |(_, new)| new)
}

/// Whether `agent` is an old name of a renamed agent: its conversations can be read, not continued.
pub fn is_retired(agent: &str) -> bool {
    let agent = agent.trim();
    RENAMED.iter().any(|(old, _)| *old == agent)
}

/// Whether `agent` is Forge, under its name or its old one (`kagent/coder`).
pub fn is_forge(agent: &str) -> bool {
    current_agent(agent) == FORGE
}

/// An agent's name in human words: the name part, its first letter capitalised and dashes as
/// spaces (`kagent/mail` → "Mail", `kagent/delegate-probe` → "Delegate probe"). A renamed agent's
/// old name reads as its new one.
pub fn human_agent(name: &str) -> String {
    let name = current_agent(name);
    let part = name.trim().rsplit('/').next().unwrap_or_default().replace('-', " ");
    let mut chars = part.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => name.trim().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn visible_agents_hides_probes() {
        let all = names(&[
            "kagent/assistant",
            "kagent/probe",
            "kagent/mail",
            "kagent/mail-probe",
            "kagent/forge",
            "kagent/delegate-probe",
            "kagent/k8s-helper",
            "kagent/linear",
        ]);
        assert_eq!(visible_agents(&all, false), names(&["kagent/assistant", "kagent/mail", "kagent/forge", "kagent/linear"]));
        assert_eq!(visible_agents(&all, true), all);
        // Only the name part counts: a namespace called probe hides nothing, a name merely
        // containing "probe" is not a probe.
        assert_eq!(visible_agents(&names(&["probe/mail", "kagent/probes", "kagent/proberx"]), false), names(&["probe/mail", "kagent/probes", "kagent/proberx"]));
        // A bare name (no namespace) is judged the same way.
        assert_eq!(visible_agents(&names(&["probe", "k8s-helper", "mail"]), false), names(&["mail"]));
    }

    #[test]
    fn human_agent_names() {
        assert_eq!(human_agent("kagent/mail"), "Mail");
        assert_eq!(human_agent("kagent/assistant"), "Assistant");
        assert_eq!(human_agent("kagent/forge"), "Forge");
        assert_eq!(human_agent("kagent/delegate-probe"), "Delegate probe");
        assert_eq!(human_agent("kagent/k8s-helper"), "K8s helper");
        assert_eq!(human_agent("coder"), "Coder");
        // The coding agent's old name reads as its new one (its old conversations are Forge's).
        assert_eq!(human_agent("kagent/coder"), "Forge");
        assert_eq!(human_agent("  kagent/linear "), "Linear");
        // Nothing to say: the name as given.
        assert_eq!(human_agent(""), "");
        assert_eq!(human_agent("kagent/"), "kagent/");
    }

    #[test]
    fn the_coder_is_now_forge() {
        assert_eq!(current_agent("kagent/coder"), "kagent/forge");
        assert_eq!(current_agent(" kagent/forge "), "kagent/forge");
        assert_eq!(current_agent("kagent/mail"), "kagent/mail");
        assert!(is_retired("kagent/coder") && !is_retired("kagent/forge") && !is_retired("other/coder"));
        assert!(is_forge("kagent/forge") && is_forge("kagent/coder") && !is_forge("kagent/mail") && !is_forge("coder"));
    }
}
