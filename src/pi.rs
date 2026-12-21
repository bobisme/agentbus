//! pi (pi-coding-agent) session → normalised events.
//!
//!   ~/.pi/agent/sessions/--<cwd slug>--/<timestamp>_<session-id>.jsonl
//!
//! The fifth host, and the closest of them to Claude in shape: one JSONL file
//! per session, written whether or not anything here is installed, with a
//! header naming the working directory and every message carrying its own
//! usage. Schema confirmed against 163 local sessions rather than recalled.
//!
//! The turn boundary is on the assistant message. `stopReason` is `toolUse`
//! while the model is calling tools and the turn goes on; `stop`, `length` and
//! `aborted` end it. `error` is the trap: pi retries a failed request with
//! backoff, and every failed attempt is persisted, so a run of `error` records
//! with no user message between them is one turn still going. Closing on
//! `error` would flash the session idle between attempts, and then close the
//! same turn again when a retry succeeded. So `error` never closes a turn here.
//! Only the extension's `agent_settled`, which pi documents as the one final
//! boundary, can say that the last failure was the last attempt — see
//! [`settled_end`].
//!
//! The file is a tree, not a list: `/tree` branches in place, so entries from
//! an abandoned branch stay where they were written. Appended order is still the
//! order things happened in, which is all a tail needs.

use crate::event::{one_line, Event, Kind};
use serde_json::Value;
use std::path::Path;

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(|x| x.as_str())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
}

/// What one session's normaliser carries between lines.
#[derive(Default)]
pub struct Turn {
    /// Whether a turn is open. A turn opened by something other than a user
    /// message — an extension's `sendMessage(..., { triggerTurn: true })` — has
    /// no prompt record, so the first assistant message of a closed turn opens
    /// one instead. Without that, such a turn ran without ever reading as
    /// working and then closed a turn nothing had opened.
    open: bool,
    /// When the open turn started, in pi's millisecond message timestamps.
    started_ms: Option<u64>,
    /// The latest assistant text this turn, as Claude's normaliser holds it:
    /// pi narrates between tool calls, and only the text before the closing
    /// message is the answer.
    answer: Option<String>,
}

/// The session id, from `<timestamp>_<session-id>.jsonl`.
///
/// The header's `id` says the same thing, but only on the first line; taking it
/// from the name means a stream resumed from a checkpoint is named before it
/// reads anything. The timestamp half never contains `_`, so the first one
/// splits, whatever a caller-supplied `--session-id` contains.
pub fn session_of(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    match stem.split_once('_') {
        Some((_, id)) if !id.is_empty() => id.to_string(),
        _ => stem,
    }
}

/// The text of a message's content, which is a string or an array of blocks.
fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(|x| x.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|x| x.as_str()))
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// A user message as what was typed.
///
/// pi writes only real prompts as user messages — tool results, `!` commands
/// and extension messages each have a role of their own — so unlike Claude and
/// Codex nothing starting with `<` is machinery to drop. It is expansion
/// instead: `/skill:name args` is stored as the whole SKILL.md wrapped in
/// `<skill>`, and an `@file` argument as the file wrapped in `<file>`. Labelled
/// verbatim, every skill invocation would read as its skill's first paragraph.
fn prompt_text(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut rest = raw.trim();
    loop {
        if let Some(body) = rest.strip_prefix("<skill ") {
            let name = attr(body, "name");
            let Some((_, after)) = body.split_once("</skill>") else {
                break;
            };
            out.push(format!("/skill:{name}"));
            rest = after.trim_start();
        } else if let Some(body) = rest.strip_prefix("<file ") {
            let name = attr(body, "name");
            let Some((_, after)) = body.split_once("</file>") else {
                break;
            };
            out.push(format!("@{name}"));
            rest = after.trim_start();
        } else {
            break;
        }
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out.join(" ")
}

/// `name="value"` out of an opening tag's attributes.
fn attr(tag: &str, name: &str) -> String {
    let head = tag.split('>').next().unwrap_or("");
    head.split_once(&format!("{name}=\""))
        .and_then(|(_, v)| v.split_once('"'))
        .map(|(v, _)| v.to_string())
        .unwrap_or_default()
}

/// Whether an assistant message's `stopReason` ends the turn. See the module
/// comment for why `error` does not.
fn closes(stop: &str) -> bool {
    matches!(stop, "stop" | "length" | "aborted")
}

/// One line of a session file.
pub fn normalize(v: &Value, session: &str, turn: &mut Turn) -> Vec<Event> {
    let ts = s(v, "timestamp").unwrap_or_default();
    let mk = |kind: Kind| Event {
        ts: ts.clone(),
        source: "pi",
        session: session.to_string(),
        kind,
    };
    let identity =
        |cwd: Option<String>, model: Option<String>, effort: Option<String>| Kind::Session {
            title: None,
            title_rank: 0,
            cwd,
            model,
            effort,
        };
    let mut out = Vec::new();

    match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
        "session" => out.push(mk(identity(s(v, "cwd"), None, None))),
        // The model selected, which may be a virtual model; the assistant
        // messages that follow name the physical one that answered, and
        // being later, they win.
        "model_change" => {
            if let Some(m) = s(v, "modelId") {
                out.push(mk(identity(None, Some(m), None)));
            }
        }
        "thinking_level_change" => {
            if let Some(e) = s(v, "thinkingLevel") {
                out.push(mk(identity(None, None, Some(e))));
            }
        }
        // `/name`, `--name`, or an extension. Typed, so rank 2, like Claude's
        // custom-title. A cleared name carries none and changes nothing.
        "session_info" => {
            if let Some(t) = s(v, "name") {
                out.push(mk(Kind::Session {
                    title: Some(one_line(&t, 120)),
                    title_rank: 2,
                    cwd: None,
                    model: None,
                    effort: None,
                }));
            }
        }
        "message" => {
            let m = v.get("message").unwrap_or(&Value::Null);
            let at_ms = m.get("timestamp").and_then(|x| x.as_u64());
            match m.get("role").and_then(|x| x.as_str()).unwrap_or("") {
                "user" => {
                    // Nothing the previous turn said is still pending — an
                    // errored turn closed by no record here leaves its last
                    // narration behind, and it is not this turn's answer.
                    turn.open = true;
                    turn.started_ms = at_ms;
                    turn.answer = None;
                    // An image-only prompt has no text, and still opens a turn:
                    // an empty prompt is the bare "working" marker.
                    let text = prompt_text(&text_of(m.get("content")));
                    out.push(mk(Kind::Prompt {
                        text: one_line(&text, 160),
                    }));
                }
                "assistant" => {
                    if !turn.open {
                        turn.open = true;
                        turn.started_ms = at_ms;
                        turn.answer = None;
                        out.push(mk(Kind::Prompt {
                            text: String::new(),
                        }));
                    }
                    let model = s(m, "model");
                    let effort = s(m, "thinkingLevel");
                    if model.is_some() || effort.is_some() {
                        out.push(mk(identity(None, model, effort)));
                    }
                    if let Some(blocks) = m.get("content").and_then(|x| x.as_array()) {
                        for b in blocks {
                            if b.get("type").and_then(|x| x.as_str()) == Some("toolCall") {
                                if let Some(name) = s(b, "name") {
                                    out.push(mk(Kind::Tool { name }));
                                }
                            }
                        }
                    }
                    let text = text_of(m.get("content"));
                    if !text.trim().is_empty() {
                        turn.answer = Some(text);
                    }
                    // Per-message, so the fold sums output. `input` excludes
                    // what was served from cache, which pi reports separately;
                    // context is all three, and is a level.
                    let usage = |k: &str| {
                        m.pointer(&format!("/usage/{k}"))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0)
                    };
                    let context = usage("input") + usage("cacheRead") + usage("cacheWrite");
                    let output = usage("output");
                    if context > 0 || output > 0 {
                        out.push(mk(Kind::Tokens {
                            limit: None,
                            output,
                            output_cumulative: false,
                            context,
                        }));
                    }
                    if closes(&s(m, "stopReason").unwrap_or_default()) {
                        turn.open = false;
                        let full = turn.answer.take();
                        out.push(mk(Kind::TurnEnd {
                            duration_ms: match (turn.started_ms.take(), at_ms) {
                                (Some(a), Some(b)) if b >= a => Some(b - a),
                                _ => None,
                            },
                            result: full.as_deref().map(|t| one_line(t, 160)),
                            result_full: full,
                        }));
                    }
                }
                // toolResult, bashExecution, system, custom: results coming
                // back, the user's own `!` commands, prompt bookkeeping, and
                // extension context. None of them is the model doing anything.
                _ => {}
            }
        }
        _ => {}
    }
    out
}

/// The turn end the transcript could not write, when pi reports it settled.
///
/// Called for the extension's `agent_settled` report. The transcript has
/// already closed every turn that ended `stop`, `length` or `aborted`, and
/// those must not close twice — a subscriber waiting on `prompt` … `turn_end`
/// would see two answers to one question. What is left is the turn whose last
/// record is an `error`: settled means pi has given up retrying, so this is
/// the only moment that turn can be known to be over.
///
/// Decided from the file rather than from the tail's state, because the report
/// and the transcript lines it follows can land in the same pass in either
/// order. Anything after that error — a new prompt typed already — means a new
/// turn is open and this report is stale, so it says nothing.
pub fn settled_end(transcript: &Path) -> Option<(Option<String>, Option<String>)> {
    let txt = std::fs::read_to_string(transcript).ok()?;
    let mut answer: Option<String> = None;
    let mut last_error = false;
    for line in txt.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|x| x.as_str()) != Some("message") {
            continue;
        }
        let m = v.get("message").unwrap_or(&Value::Null);
        match m.get("role").and_then(|x| x.as_str()).unwrap_or("") {
            "user" => {
                answer = None;
                last_error = false;
            }
            "assistant" => {
                let text = text_of(m.get("content"));
                if !text.trim().is_empty() {
                    answer = Some(text);
                }
                let stop = s(m, "stopReason").unwrap_or_default();
                last_error = stop == "error";
                if closes(&stop) {
                    answer = None;
                }
            }
            _ => {}
        }
    }
    if !last_error {
        return None;
    }
    Some((answer.as_deref().map(|t| one_line(t, 160)), answer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(text: &str, ms: u64) -> Value {
        json!({"type":"message","timestamp":"2026-11-25T22:05:39.002Z",
               "message":{"role":"user","content":[{"type":"text","text":text}],"timestamp":ms}})
    }

    fn assistant(content: Value, stop: &str, ms: u64) -> Value {
        json!({"type":"message","timestamp":"2026-11-25T22:05:40.002Z",
               "message":{"role":"assistant","content":content,"model":"m","stopReason":stop,
                          "usage":{"input":10,"output":5,"cacheRead":100,"cacheWrite":1},
                          "timestamp":ms}})
    }

    fn kinds(events: &[Event]) -> Vec<&'static str> {
        events
            .iter()
            .map(|e| match &e.kind {
                Kind::Prompt { .. } => "prompt",
                Kind::TurnEnd { .. } => "turn_end",
                Kind::Tool { .. } => "tool",
                Kind::Tokens { .. } => "tokens",
                Kind::Session { .. } => "session",
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn session_comes_from_the_file_name() {
        let p = Path::new(
            "/h/.pi/agent/sessions/--home-u-src--/2026-11-25T22-05-35-918Z_01a2-72.jsonl",
        );
        assert_eq!(session_of(p), "01a2-72");
        assert_eq!(
            session_of(Path::new("/x/2026-01-01T00-00-00-000Z_my_id.jsonl")),
            "my_id"
        );
    }

    #[test]
    fn a_turn_runs_from_prompt_to_its_closing_message() {
        let mut t = Turn::default();
        let call = json!([{"type":"text","text":"looking"},
                          {"type":"toolCall","id":"1","name":"bash","arguments":{}}]);
        let done = json!([{"type":"thinking","thinking":"hm"},{"type":"text","text":"All done.\n\nDetails."}]);
        assert_eq!(
            kinds(&normalize(&user("fix it", 1000), "s", &mut t)),
            ["prompt"]
        );
        assert_eq!(
            kinds(&normalize(&assistant(call, "toolUse", 2000), "s", &mut t)),
            ["session", "tool", "tokens"]
        );
        let end = normalize(&assistant(done, "stop", 4500), "s", &mut t);
        assert_eq!(kinds(&end), ["session", "tokens", "turn_end"]);
        let Kind::TurnEnd {
            duration_ms,
            result,
            result_full,
        } = &end[2].kind
        else {
            unreachable!()
        };
        assert_eq!(*duration_ms, Some(3500));
        assert_eq!(result.as_deref(), Some("All done. Details."));
        assert_eq!(result_full.as_deref(), Some("All done.\n\nDetails."));
        let Kind::Tokens {
            output, context, ..
        } = &end[1].kind
        else {
            unreachable!()
        };
        assert_eq!((*output, *context), (5, 111));
    }

    /// The retry trap: failed attempts are persisted, and none closes the turn.
    #[test]
    fn an_error_is_not_a_turn_end() {
        let mut t = Turn::default();
        normalize(&user("go", 0), "s", &mut t);
        for _ in 0..3 {
            let e = normalize(&assistant(json!([]), "error", 1), "s", &mut t);
            assert!(!kinds(&e).contains(&"turn_end"));
        }
        let ok = normalize(
            &assistant(json!([{"type":"text","text":"ok"}]), "stop", 9),
            "s",
            &mut t,
        );
        assert_eq!(kinds(&ok).iter().filter(|k| **k == "turn_end").count(), 1);
    }

    #[test]
    fn a_turn_no_prompt_opened_is_opened_by_its_first_reply() {
        let mut t = Turn::default();
        let e = normalize(
            &assistant(json!([{"type":"text","text":"hi"}]), "stop", 5),
            "s",
            &mut t,
        );
        assert_eq!(kinds(&e), ["prompt", "session", "tokens", "turn_end"]);
        let Kind::Prompt { text } = &e[0].kind else {
            unreachable!()
        };
        assert!(text.is_empty(), "a marker, so the label is kept");
    }

    #[test]
    fn expansions_are_labelled_as_typed() {
        let skill = "<skill name=\"caveman\" location=\"/x/SKILL.md\">\nReferences are...\n</skill>\n\nhow do today";
        assert_eq!(prompt_text(skill), "/skill:caveman how do today");
        let file = "<file name=\"/tmp/q.md\">\nWhat is it?\n</file>\n";
        assert_eq!(prompt_text(file), "@/tmp/q.md");
        assert_eq!(prompt_text("<b>bold</b> is fine"), "<b>bold</b> is fine");
        assert_eq!(
            prompt_text("<skill name=\"x\">unterminated"),
            "<skill name=\"x\">unterminated"
        );
    }

    #[test]
    fn non_model_records_say_nothing() {
        let mut t = Turn::default();
        for role in ["toolResult", "bashExecution", "system"] {
            let v = json!({"type":"message","message":{"role":role,"content":"x"}});
            assert!(normalize(&v, "s", &mut t).is_empty());
        }
        assert!(normalize(&json!({"type":"custom_message","content":"x"}), "s", &mut t).is_empty());
    }

    fn file(name: &str, lines: &[Value]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agentbus-pi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        let txt: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        std::fs::write(&p, txt.join("\n") + "\n").unwrap();
        p
    }

    #[test]
    fn settling_closes_only_a_turn_the_transcript_left_open() {
        let narrated = json!([{"type":"text","text":"trying"}]);
        let failed = file(
            "failed.jsonl",
            &[user("go", 0), assistant(narrated.clone(), "error", 1)],
        );
        assert_eq!(
            settled_end(&failed),
            Some((Some("trying".into()), Some("trying".into())))
        );
        let ok = file(
            "ok.jsonl",
            &[user("go", 0), assistant(narrated.clone(), "stop", 1)],
        );
        assert_eq!(settled_end(&ok), None, "already closed by the transcript");
        let moved_on = file(
            "moved.jsonl",
            &[
                user("go", 0),
                assistant(narrated, "error", 1),
                user("again", 2),
            ],
        );
        assert_eq!(settled_end(&moved_on), None, "a new turn is open");
    }
}
