//! What an agent missed: in a conversation with several agents, each has its own kagent session
//! and sees only its own turns. Before a message goes to one of them, Botabot sends along what
//! was said since that agent last spoke.

use std::time::SystemTime;

/// One message in a conversation, from the person ("You") or an agent (its short name).
pub struct Line {
    pub at: SystemTime,
    pub who: String,
    pub text: String,
}

/// The most catch-up text sent with one message; the oldest lines go first.
pub const CAP: usize = 8000;

/// The lines after `since` (all of them when the agent hasn't spoken yet), oldest first, as a
/// preamble for the next message; `None` when there's nothing new. Past `cap` characters the
/// oldest lines are dropped whole and a note says so.
pub fn catch_up(lines: &[Line], since: Option<SystemTime>, cap: usize) -> Option<String> {
    let mut new: Vec<&Line> = lines.iter().filter(|l| since.is_none_or(|s| l.at > s)).collect();
    if new.is_empty() {
        return None;
    }
    new.sort_by_key(|l| l.at);
    let rendered: Vec<String> = new.iter().map(|l| format!("{}: {}\n", l.who, l.text.trim())).collect();
    // Keep the newest lines that fit.
    let mut kept = 0;
    let mut used = 0;
    for r in rendered.iter().rev() {
        if used + r.len() > cap {
            break;
        }
        used += r.len();
        kept += 1;
    }
    let mut out = String::from("Earlier in this conversation:\n\n");
    if kept < rendered.len() {
        out.push_str("(earlier messages omitted)\n");
    }
    for r in &rendered[rendered.len() - kept..] {
        out.push_str(r);
    }
    out.push_str("\n---\n\n");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn line(secs: u64, who: &str, text: &str) -> Line {
        Line { at: t(secs), who: who.into(), text: text.into() }
    }

    fn three() -> Vec<Line> {
        vec![line(1, "You", "first"), line(2, "assistant", "second"), line(3, "You", "third")]
    }

    #[test]
    fn catch_up_only_after_since() {
        let got = catch_up(&three(), Some(t(1)), CAP).unwrap();
        assert!(got.starts_with("Earlier in this conversation:\n\n"));
        assert!(got.contains("assistant: second") && got.contains("You: third"));
        assert!(!got.contains("first"));
        assert!(got.ends_with("\n\n---\n\n"));
    }

    #[test]
    fn catch_up_none_when_nothing_new() {
        assert!(catch_up(&three(), Some(t(3)), CAP).is_none());
        assert!(catch_up(&[], None, CAP).is_none());
    }

    #[test]
    fn catch_up_for_newcomer_includes_everything() {
        let got = catch_up(&three(), None, CAP).unwrap();
        assert!(got.contains("You: first") && got.contains("assistant: second") && got.contains("You: third"));
    }

    #[test]
    fn catch_up_caps_oldest_first() {
        let lines = vec![
            line(1, "You", &"a".repeat(30)),
            line(2, "assistant", &"b".repeat(30)),
            line(3, "You", "newest"),
        ];
        let got = catch_up(&lines, None, 50).unwrap();
        assert!(got.contains("(earlier messages omitted)\n"));
        assert!(got.contains("You: newest"));
        assert!(!got.contains("aaaa"));
        let body = got.trim_start_matches("Earlier in this conversation:\n\n").trim_end_matches("\n\n---\n\n");
        let kept = body.trim_start_matches("(earlier messages omitted)\n");
        assert!(kept.len() <= 50, "kept {} chars: {kept:?}", kept.len());
    }
}
