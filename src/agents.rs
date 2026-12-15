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

/// An agent's name in human words: the name part, its first letter capitalised and dashes as
/// spaces (`kagent/mail` → "Mail", `kagent/delegate-probe` → "Delegate probe").
pub fn human_agent(name: &str) -> String {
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
            "kagent/coder",
            "kagent/delegate-probe",
            "kagent/k8s-helper",
            "kagent/linear",
        ]);
        assert_eq!(visible_agents(&all, false), names(&["kagent/assistant", "kagent/mail", "kagent/coder", "kagent/linear"]));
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
        assert_eq!(human_agent("kagent/coder"), "Coder");
        assert_eq!(human_agent("kagent/delegate-probe"), "Delegate probe");
        assert_eq!(human_agent("kagent/k8s-helper"), "K8s helper");
        assert_eq!(human_agent("coder"), "Coder");
        assert_eq!(human_agent("  kagent/linear "), "Linear");
        // Nothing to say: the name as given.
        assert_eq!(human_agent(""), "");
        assert_eq!(human_agent("kagent/"), "kagent/");
    }
}
