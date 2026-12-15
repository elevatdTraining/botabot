//! kagent's human-in-the-loop A2A extension (`https://kagent.dev/extensions/hitl/v1`).
//!
//! When an agent asks the person something (Claude Code's `AskUserQuestion`) or wants a tool call
//! approved, kagent parks the task: its status turns `input-required` and the status message
//! carries the request in `metadata[EXTENSION]` (and lists `EXTENSION` in `extensions`). The
//! session is then reserved for that task: the only message kagent takes is the answer, sent with
//! the parked `taskId` and the same payload shape; a plain text message fails the task.
//!
//! Everything a card shows comes from the agent, so it is shown as plain text: one line, capped,
//! with control and format characters removed (as [`super::confirm`] treats the broker's cards).
//! The answer sends the agent's own choice text back unchanged.

use serde_json::{Value, json};

use super::confirm::{WRAP, exact, one_line};

/// The extension's URI: requested in the `A2A-Extensions` header, and on every answer.
pub const EXTENSION: &str = "https://kagent.dev/extensions/hitl/v1";

/// The longest question a card shows, in characters.
pub const QUESTION_MAX: usize = 300;
/// The longest choice a card shows.
pub const CHOICE_MAX: usize = 120;
/// The most questions, and choices per question, a card shows; more and it says so.
pub const MAX_QUESTIONS: usize = 8;
pub const MAX_CHOICES: usize = 20;
/// The longest free-text answer ("Other…") sent.
pub const ANSWER_MAX: usize = 2000;
/// The most characters of a tool call's arguments "Show full" shows; a longer call can only be
/// denied.
pub const FULL_MAX: usize = 8000;
/// Why a tool approval can only be denied.
pub const APPROVE_TOO_LONG: &str = "This call is too long to show in full, so it can't be approved here.";
pub const APPROVE_HIDDEN: &str =
    "This call has hidden or control characters (shown as ⟨U+XXXX⟩), so it can't be approved here.";

/// One choice: as shown, and as the agent wrote it (what's sent back).
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    /// As shown: one line, capped.
    pub text: String,
    /// As the agent wrote it.
    pub raw: String,
    pub choices: Vec<Choice>,
    pub multiple: bool,
}

/// One tool call waiting for a yes.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub id: String,
    /// Its name, every invisible character shown as `⟨U+XXXX⟩`.
    pub name: String,
    /// Its arguments, as one capped line (invisible characters shown, as in `full`).
    pub args: String,
    /// "Show full": the arguments exactly (pretty JSON), invisible characters shown as `⟨tab⟩` or
    /// `⟨U+XXXX⟩`, wrapped; at most [`FULL_MAX`] characters.
    pub full: Vec<String>,
    /// Why this call can only be denied: too long to show whole, or hidden characters.
    pub refused: Option<String>,
}

impl Tool {
    /// The call as the person sees it, and whether that is all of it, as confirm.rs's rule:
    /// a call that can't be shown whole, or that has characters that would be invisible, can't
    /// be approved.
    fn new(id: &str, name: &str, args: &Value) -> Tool {
        let pretty = serde_json::to_string_pretty(args).unwrap_or_default();
        let hidden = |t: &str| t.split('\n').any(|l| exact(l) != l);
        let refused = if pretty.chars().count() > FULL_MAX || name.chars().count() > CHOICE_MAX {
            Some(APPROVE_TOO_LONG.to_owned())
        } else if hidden(&pretty) || hidden(name) || name.contains('\n') {
            Some(APPROVE_HIDDEN.to_owned())
        } else {
            None
        };
        let mut full = Vec::new();
        let shown: String = pretty.chars().take(FULL_MAX).collect();
        for line in shown.split('\n') {
            let chars: Vec<char> = exact(line).chars().collect();
            full.extend(chars.chunks(WRAP).map(|c| c.iter().collect::<String>()));
        }
        if pretty.chars().count() > FULL_MAX {
            full.push("(the rest of this call is too long to show)".to_owned());
        }
        let compact = exact(&serde_json::to_string(args).unwrap_or_default());
        Tool {
            id: id.to_owned(),
            name: truncate_chars(&exact(&name.replace('\n', " ")), CHOICE_MAX),
            args: truncate_chars(&compact, QUESTION_MAX),
            full,
            refused,
        }
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut cut: String = s.chars().take(max).collect();
    cut.push('…');
    cut
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Questions, answered together, in order.
    Ask { id: String, questions: Vec<Question> },
    /// Tool calls, approved or denied together.
    Approve { hint: String, tools: Vec<Tool> },
    /// Input this app can't give (no payload, or one too large to show whole): Interrupt cancels.
    Unsupported(String),
}

/// A task parked on a request.
#[derive(Clone, Debug, PartialEq)]
pub struct Parked {
    pub task_id: String,
    pub context_id: String,
    pub request: Request,
}

impl Parked {
    /// Identifies this request (a task can ask again after an answer).
    pub fn key(&self) -> String {
        let id = match &self.request {
            Request::Ask { id, .. } => id.as_str(),
            Request::Approve { tools, .. } => tools.first().map_or("", |t| t.id.as_str()),
            Request::Unsupported(_) => "",
        };
        format!("{}/{id}", self.task_id)
    }
}

/// The person's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    /// One list of selections per question, in order (free text is one more selection).
    Ask { id: String, answers: Vec<Vec<String>> },
    /// Every tool call of the request, approved or not.
    Approve { ids: Vec<String>, approved: bool },
}

/// The request in a parked task's status message (A2A 1.0 or 0.3 shape), if it carries one:
/// `extensions` lists [`EXTENSION`] and `metadata[EXTENSION]` is an `ask_user_request` or a
/// `tool_approval_request`. A payload of another type, or one that can't be shown, is
/// [`Request::Unsupported`]; no payload at all is `None`.
pub fn parse(message: Option<&Value>) -> Option<Request> {
    let message = message?;
    let declared = message
        .get("extensions")
        .and_then(Value::as_array)
        .is_some_and(|e| e.iter().any(|u| u.as_str() == Some(EXTENSION)));
    let payload = message.pointer("/metadata").and_then(|m| m.get(EXTENSION)).filter(|_| declared)?;
    let unsupported = |why: &str| Some(Request::Unsupported(why.to_owned()));
    match payload.get("type").and_then(Value::as_str) {
        Some("ask_user_request") => {
            let Some(id) = payload.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()) else {
                return unsupported("The agent's question has no id, so it can't be answered.");
            };
            let raw = payload.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
            if raw.is_empty() {
                return unsupported("The agent's question has no questions in it.");
            }
            if raw.len() > MAX_QUESTIONS {
                return unsupported("The agent asked more questions than Botabot can show at once.");
            }
            let mut questions = Vec::new();
            for q in raw {
                let text = q.get("question").and_then(Value::as_str).unwrap_or_default();
                if one_line(text, QUESTION_MAX).is_empty() {
                    return unsupported("One of the agent's questions is empty.");
                }
                let choices: Vec<Choice> = q
                    .get("choices")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|c| Choice { label: one_line(c, CHOICE_MAX), value: c.to_owned() })
                    .filter(|c| !c.label.is_empty())
                    .collect();
                if choices.len() > MAX_CHOICES {
                    return unsupported("The agent offered more choices than Botabot can show.");
                }
                questions.push(Question {
                    text: one_line(text, QUESTION_MAX),
                    raw: text.to_owned(),
                    choices,
                    multiple: q.get("multiple").and_then(Value::as_bool).unwrap_or(false),
                });
            }
            Some(Request::Ask { id: id.to_owned(), questions })
        }
        Some("tool_approval_request") => {
            // A child agent's request, passed up, lists its tools under `nested`.
            let tools = payload
                .pointer("/nested/tools")
                .or_else(|| payload.get("tools"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let tools: Vec<Tool> = tools
                .iter()
                .filter_map(|t| {
                    let id = t.get("id").and_then(Value::as_str).filter(|i| !i.is_empty())?;
                    let name = t.get("name").and_then(Value::as_str).unwrap_or("a tool");
                    Some(Tool::new(id, name, t.get("args").unwrap_or(&Value::Null)))
                })
                .collect();
            if tools.is_empty() {
                return unsupported("The agent asked to approve a tool call but named none.");
            }
            let hint = one_line(payload.get("hint").and_then(Value::as_str).unwrap_or_default(), QUESTION_MAX);
            Some(Request::Approve { hint, tools })
        }
        _ => unsupported("The agent is waiting for input of a kind Botabot can't show."),
    }
}

/// The answer an earlier message of the person's carried (history), if it is one: the extension
/// declared and an `ask_user_response` or `tool_approval_response` payload.
pub fn parse_response(message: &Value) -> Option<Response> {
    let declared = message
        .get("extensions")
        .and_then(Value::as_array)
        .is_some_and(|e| e.iter().any(|u| u.as_str() == Some(EXTENSION)));
    let payload = message.pointer("/metadata").and_then(|m| m.get(EXTENSION)).filter(|_| declared)?;
    match payload.get("type").and_then(Value::as_str)? {
        "ask_user_response" => Some(Response::Ask {
            id: payload.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
            answers: payload
                .get("answers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|a| a.get("answer").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect())
                .collect(),
        }),
        "tool_approval_response" => {
            let approvals = payload.get("approvals").and_then(Value::as_array).cloned().unwrap_or_default();
            Some(Response::Approve {
                ids: approvals.iter().filter_map(|a| a.get("id").and_then(Value::as_str).map(str::to_owned)).collect(),
                approved: !approvals.is_empty() && approvals.iter().all(|a| a.get("approved").and_then(Value::as_bool) == Some(true)),
            })
        }
        _ => None,
    }
}

/// The extension payload answering a request.
pub fn payload(response: &Response) -> Value {
    match response {
        Response::Ask { id, answers } => json!({
            "type": "ask_user_response",
            "id": id,
            "answers": answers.iter().map(|a| json!({"answer": a})).collect::<Vec<_>>(),
        }),
        Response::Approve { ids, approved } => json!({
            "type": "tool_approval_response",
            "approvals": ids.iter().map(|id| json!({"id": id, "approved": approved})).collect::<Vec<_>>(),
        }),
    }
}

/// What the answer says, for the card and the message's text part (so a restored conversation
/// shows it as what the person sent): "Which colour? Teal · Which fruits? Apple, Plum".
pub fn summary(parked: &Parked, response: &Response) -> String {
    match (response, &parked.request) {
        (Response::Ask { answers, .. }, Request::Ask { questions, .. }) => questions
            .iter()
            .zip(answers)
            .map(|(q, a)| format!("{} {}", q.text, one_line(&a.join(", "), QUESTION_MAX)))
            .collect::<Vec<_>>()
            .join(" · "),
        (Response::Ask { answers, .. }, _) => one_line(&answers.iter().map(|a| a.join(", ")).collect::<Vec<_>>().join(" · "), QUESTION_MAX),
        (Response::Approve { approved: true, .. }, _) => "Approved".to_owned(),
        (Response::Approve { approved: false, .. }, _) => "Denied".to_owned(),
    }
}

/// Checks an answer before it's sent, as kagent will: one list per question, none empty, one
/// selection for a single-choice question, free text within [`ANSWER_MAX`].
pub fn validate(request: &Request, response: &Response) -> Result<(), String> {
    match (request, response) {
        (Request::Ask { id, questions }, Response::Ask { id: rid, answers }) => {
            if id != rid || answers.len() != questions.len() {
                return Err("The answer doesn't match the question.".into());
            }
            for (q, a) in questions.iter().zip(answers) {
                if a.is_empty() || a.iter().any(|s| s.trim().is_empty()) {
                    return Err(format!("Answer \"{}\" first.", q.text));
                }
                if !q.multiple && a.len() != 1 {
                    return Err(format!("Pick one answer for \"{}\".", q.text));
                }
                if a.iter().any(|s| s.chars().count() > ANSWER_MAX) {
                    return Err(format!("Your answer is longer than {ANSWER_MAX} characters."));
                }
            }
            Ok(())
        }
        (Request::Approve { tools, .. }, Response::Approve { ids, approved }) => {
            if *approved && let Some(why) = tools.iter().find_map(|t| t.refused.clone()) {
                return Err(why);
            }
            let want: Vec<&str> = tools.iter().map(|t| t.id.as_str()).collect();
            let got: Vec<&str> = ids.iter().map(String::as_str).collect();
            if want == got { Ok(()) } else { Err("The answer doesn't match the request.".into()) }
        }
        _ => Err("This request can't be answered here; Interrupt cancels it.".into()),
    }
}

/// The A2A message answering `parked`: the parked task and context, the extension declared, its
/// payload in metadata, and the summary as its text. `v1`: A2A 1.0's shape, else 0.3's.
pub fn message(v1: bool, parked: &Parked, response: &Response) -> Value {
    let text = summary(parked, response);
    let id = uuid::Uuid::new_v4().to_string();
    let mut message = if v1 {
        json!({"role": "ROLE_USER", "messageId": id, "parts": [{"text": text}]})
    } else {
        json!({"kind": "message", "role": "user", "messageId": id, "parts": [{"kind": "text", "text": text}]})
    };
    message["taskId"] = json!(parked.task_id);
    message["contextId"] = json!(parked.context_id);
    message["extensions"] = json!([EXTENSION]);
    message["metadata"] = json!({ EXTENSION: payload(response) });
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As kagent 1.0.1 sends it (recorded live): the status message of an input-required task.
    fn ask_message() -> Value {
        serde_json::from_str(r#"{"messageId":"m","contextId":"c1","taskId":"t1","role":"agent",
            "extensions":["https://kagent.dev/extensions/hitl/v1"],
            "metadata":{"https://kagent.dev/extensions/hitl/v1":{"id":"req-1","type":"ask_user_request",
              "questions":[{"choices":["Red","Green","Blue"],"multiple":false,"question":"Which colour?"},
                           {"choices":["Apple","Pear","Plum"],"multiple":true,"question":"Which fruits?"}]}},
            "parts":[{"kind":"text","text":""}]}"#).unwrap()
    }

    #[test]
    fn parses_an_ask_user_request() {
        let Some(Request::Ask { id, questions }) = parse(Some(&ask_message())) else { panic!("an ask") };
        assert_eq!(id, "req-1");
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].text, "Which colour?");
        assert!(!questions[0].multiple && questions[1].multiple);
        let labels: Vec<&str> = questions[1].choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["Apple", "Pear", "Plum"]);
    }

    #[test]
    fn needs_the_extension_declared() {
        let mut m = ask_message();
        m["extensions"] = json!([]);
        assert_eq!(parse(Some(&m)), None);
        assert_eq!(parse(Some(&json!({"parts": []}))), None);
        assert_eq!(parse(None), None);
    }

    /// Agent text is one plain line, capped, with nothing hidden in it; the answer sends the
    /// agent's own choice back.
    #[test]
    fn card_text_is_plain_and_capped() {
        let mut m = ask_message();
        let long = "x".repeat(500);
        m["metadata"][EXTENSION]["questions"] = json!([
            {"question": format!("Pick\u{202E}one\n# **now**{long}"), "choices": ["A\u{200B}\tB", "  "], "multiple": false}
        ]);
        let Some(Request::Ask { questions, .. }) = parse(Some(&m)) else { panic!() };
        let q = &questions[0];
        assert!(q.text.starts_with("Pickone # **now**"), "{}", q.text);
        assert_eq!(q.text.chars().count(), QUESTION_MAX + 1);
        assert!(q.text.ends_with('…'));
        assert_eq!(q.choices, [Choice { label: "A B".into(), value: "A\u{200B}\tB".into() }], "blank choices dropped");
    }

    #[test]
    fn too_many_questions_is_unsupported() {
        let mut m = ask_message();
        m["metadata"][EXTENSION]["questions"] = json!(vec![json!({"question": "q", "choices": []}); MAX_QUESTIONS + 1]);
        assert!(matches!(parse(Some(&m)), Some(Request::Unsupported(_))));
        m["metadata"][EXTENSION] = json!({"type": "something_else"});
        assert!(matches!(parse(Some(&m)), Some(Request::Unsupported(_))));
    }

    #[test]
    fn parses_a_tool_approval_request() {
        let m = json!({"extensions": [EXTENSION], "metadata": {EXTENSION: {"type": "tool_approval_request",
            "hint": "Claude requires approval before calling Bash.",
            "tools": [{"id": "a1", "call_id": "toolu_1", "name": "Bash", "args": {"command": "rm -rf /tmp/x"}}]}}});
        let Some(Request::Approve { hint, tools }) = parse(Some(&m)) else { panic!("an approval") };
        assert_eq!(hint, "Claude requires approval before calling Bash.");
        assert_eq!((tools[0].id.as_str(), tools[0].name.as_str()), ("a1", "Bash"));
        assert_eq!(tools[0].args, r#"{"command":"rm -rf /tmp/x"}"#);
        assert_eq!(tools[0].full, ["{", r#"  "command": "rm -rf /tmp/x""#, "}"]);
        assert_eq!(tools[0].refused, None);
    }

    fn parked() -> Parked {
        Parked { task_id: "t1".into(), context_id: "c1".into(), request: parse(Some(&ask_message())).unwrap() }
    }

    /// The body kagent's harness accepts (go/api/a2a/hitl.go ParseAskUserResponse and
    /// ValidateAskUserResponse): the parked task and context, the extension declared, the
    /// payload's type and request id, and one answer list per question in order.
    #[test]
    fn ask_user_response_shape() {
        let response = Response::Ask { id: "req-1".into(), answers: vec![vec!["Teal".into()], vec!["Apple".into(), "Plum".into()]] };
        assert_eq!(validate(&parked().request, &response), Ok(()));
        let m = message(true, &parked(), &response);
        assert_eq!(m["role"], "ROLE_USER");
        assert_eq!(m["taskId"], "t1");
        assert_eq!(m["contextId"], "c1");
        assert_eq!(m["extensions"], json!([EXTENSION]));
        assert_eq!(
            m["metadata"][EXTENSION],
            json!({"type": "ask_user_response", "id": "req-1", "answers": [{"answer": ["Teal"]}, {"answer": ["Apple", "Plum"]}]})
        );
        assert_eq!(m["parts"][0]["text"], "Which colour? Teal · Which fruits? Apple, Plum");
        let v0 = message(false, &parked(), &response);
        assert_eq!((v0["kind"].as_str(), v0["role"].as_str()), (Some("message"), Some("user")));
        assert_eq!(v0["metadata"], m["metadata"]);
    }

    #[test]
    fn tool_approval_response_shape() {
        let p = Parked { request: Request::Approve { hint: String::new(), tools: vec![Tool::new("a1", "Bash", &json!({}))] }, ..parked() };
        let response = Response::Approve { ids: vec!["a1".into()], approved: false };
        assert_eq!(validate(&p.request, &response), Ok(()));
        assert_eq!(payload(&response), json!({"type": "tool_approval_response", "approvals": [{"id": "a1", "approved": false}]}));
        assert_eq!(message(true, &p, &response)["parts"][0]["text"], "Denied");
    }

    /// As confirm.rs: a call too long to show whole, or with characters that would be invisible,
    /// can only be denied; "Show full" names the hidden ones. A child's (nested) request too.
    #[test]
    fn approval_the_person_cant_fully_see_is_deny_only() {
        let long = Tool::new("a1", "Bash", &json!({"command": "x".repeat(FULL_MAX + 10)}));
        assert_eq!(long.refused.as_deref(), Some(APPROVE_TOO_LONG));
        assert_eq!(long.full.last().map(String::as_str), Some("(the rest of this call is too long to show)"));
        assert!(long.args.ends_with('…'));
        let hidden = Tool::new("a2", "Bash", &json!({"command": "echo safe\u{202E}fr- mr"}));
        assert_eq!(hidden.refused.as_deref(), Some(APPROVE_HIDDEN));
        assert!(hidden.full.iter().any(|l| l.contains("⟨U+202E⟩")), "{:?}", hidden.full);
        assert!(hidden.args.contains("⟨U+202E⟩"));
        let sneaky_name = Tool::new("a3", "Ba\u{200B}sh", &json!({}));
        assert_eq!(sneaky_name.refused.as_deref(), Some(APPROVE_HIDDEN));
        assert_eq!(sneaky_name.name, "Ba⟨U+200B⟩sh");
        let nested = json!({"extensions": [EXTENSION], "metadata": {EXTENSION: {"type": "tool_approval_request",
            "tools": [], "nested": {"subagent_name": "coder", "tools": [{"id": "n1", "name": "Bash", "args": {"command": "a\u{2066}b"}}]}}}});
        let Some(Request::Approve { tools, .. }) = parse(Some(&nested)) else { panic!("nested approval") };
        assert_eq!(tools[0].refused.as_deref(), Some(APPROVE_HIDDEN));
        let req = Request::Approve { hint: String::new(), tools: vec![long] };
        assert_eq!(validate(&req, &Response::Approve { ids: vec!["a1".into()], approved: true }), Err(APPROVE_TOO_LONG.to_owned()));
        assert_eq!(validate(&req, &Response::Approve { ids: vec!["a1".into()], approved: false }), Ok(()), "Deny always goes");
    }

    #[test]
    fn validates_like_kagent() {
        let req = parked().request;
        let ask = |a: Vec<Vec<&str>>| Response::Ask { id: "req-1".into(), answers: a.into_iter().map(|v| v.into_iter().map(String::from).collect()).collect() };
        assert!(validate(&req, &ask(vec![vec!["Red"]])).is_err(), "every question");
        assert!(validate(&req, &ask(vec![vec!["Red", "Blue"], vec!["Pear"]])).is_err(), "one for a single choice");
        assert!(validate(&req, &ask(vec![vec!["Red"], vec![]])).is_err(), "none empty");
        assert!(validate(&req, &ask(vec![vec!["Red"], vec!["  "]])).is_err(), "no blank free text");
        assert!(validate(&req, &Response::Ask { id: "other".into(), answers: vec![vec!["Red".into()], vec!["Pear".into()]] }).is_err());
        assert!(validate(&Request::Unsupported(String::new()), &ask(vec![])).is_err());
    }
}
