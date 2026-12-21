//! Codex rollout → normalised events.
//!
//! Codex has the cleaner stream of the two: explicit `task_started` /
//! `task_complete` turn boundaries, a running token total, and the final message
//! carried on the completion event. Schema confirmed against live rollouts.
//!
//! Codex subagents get their own rollout file rather than a nested directory.
//! Its `session_meta` names it via `agent_nickname` — and records its *parent's*
//! id in `session_id`, with its own in `id`. That asymmetry is a trap: read the
//! usual way, a subagent's prompts get filed under the parent and overwrite the
//! parent's label with whatever the subagent was told to do.

use crate::event::{one_line, Edit, Event, Kind};
use serde_json::Value;

/// The tool a record invokes, if it invokes one.
///
/// Codex spells this two ways and uses both heavily — `custom_tool_call` for
/// its built-ins like `exec` and `apply_patch`, `function_call` for the rest
/// including agent orchestration. Matching only one silently halves the count.
/// The `*_output` records are the results coming back, and must not be counted
/// again.
fn tool_of(payload: &Value) -> Option<String> {
    match payload.get("type").and_then(|x| x.as_str())? {
        "custom_tool_call" | "function_call" | "local_shell_call" => {}
        _ => return None,
    }
    s(payload, "name").or_else(|| s(payload, "tool_name"))
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(|x| x.as_str())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
}

/// If this line marks a rollout as a subagent's, returns (parent, own id, name).
///
/// The trap is that a subagent's `session_meta.payload.session_id` is its
/// *parent's* id, with its own in a separate `id` field. Reading session_id the
/// usual way therefore files the subagent's prompts under the parent and
/// overwrites the parent's label with whatever the subagent was told to do.
pub fn subagent_of(v: &Value) -> Option<(String, String, String)> {
    if v.get("type").and_then(|x| x.as_str()) != Some("session_meta") {
        return None;
    }
    let p = |k: &str| {
        v.pointer(&format!("/payload/{k}"))
            .and_then(|x| x.as_str())
            .filter(|x| !x.is_empty())
            .map(|x| x.to_string())
    };
    let nick = p("agent_nickname")?;
    Some((p("session_id")?, p("id")?, nick))
}

/// One line of a subagent's own rollout, reported against its parent.
///
/// Never asserts a state: the parent's hooks witness the lifecycle and report
/// start and stop, and a rollout line arriving afterwards must not un-finish a
/// subagent that has already completed.
pub fn normalize_subagent(v: &Value, parent: &str, agent_id: &str, nickname: &str) -> Vec<Event> {
    let ts = s(v, "timestamp").unwrap_or_default();
    let mut description = None;
    let mut result = None;
    let mut tool = None;
    let mut outcome = None;
    // A subagent's own turn_context names its model and effort, which may
    // differ from its parent's.
    let model = v
        .pointer("/payload/model")
        .and_then(|x| x.as_str())
        .map(|x| x.to_string());
    let effort = v
        .pointer("/payload/effort")
        .and_then(|x| x.as_str())
        .map(|x| x.to_string());

    if v.get("type").and_then(|x| x.as_str()) != Some("session_meta") {
        let payload = v.get("payload").unwrap_or(&Value::Null);
        match payload.get("type").and_then(|x| x.as_str()).unwrap_or("") {
            // The first user message that is not an XML-ish preamble is the task.
            "user_message" => {
                if let Some(t) = s(payload, "message") {
                    if !t.trim_start().starts_with('<') {
                        description = Some(one_line(&t, 120));
                    }
                }
            }
            "task_complete" => {
                result = s(payload, "last_agent_message").map(|t| one_line(&t, 160));
            }
            "item_completed" => outcome = outcome_of(payload, Some(agent_id)),
            // Anything else still dates the subagent, which is the only way
            // its start time is known — its start hook carries no timestamp.
            _ => tool = tool_of(payload),
        }
    }

    let mut out = Vec::new();
    if let Some(kind) = outcome {
        out.push(Event {
            ts: ts.clone(),
            source: "codex",
            session: parent.to_string(),
            kind,
        });
    }
    out.push(Event {
        ts,
        source: "codex",
        session: parent.to_string(),
        kind: Kind::Subagent {
            id: agent_id.to_string(),
            state: "",
            agent_type: Some(nickname.to_string()),
            description,
            result,
            model,
            effort,
            tool,
        },
    });
    out
}

pub fn normalize(v: &Value, fallback_session: &str) -> Vec<Event> {
    let session = v
        .pointer("/payload/session_id")
        .and_then(|x| x.as_str())
        .map(|x| x.to_string())
        .unwrap_or_else(|| fallback_session.to_string());
    let ts = s(v, "timestamp").unwrap_or_default();
    let mk = |kind: Kind| Event {
        ts: ts.clone(),
        source: "codex",
        session: session.clone(),
        kind,
    };
    let mut out = Vec::new();

    if v.get("type").and_then(|x| x.as_str()) == Some("session_meta") {
        out.push(mk(Kind::Session {
            // Codex has no session title of its own; the roster falls back to
            // the prompt, which is why the label matters more here.
            title: None,
            title_rank: 0,
            effort: None,
            cwd: v
                .pointer("/payload/cwd")
                .and_then(|x| x.as_str())
                .map(|x| x.to_string()),
            // Not model_provider, which is just "openai". session_meta does
            // not name the model at all; turn_context does, below.
            model: None,
        }));
        return out;
    }

    // Emitted at the start of every turn, and the only record that names the
    // model rather than its vendor.
    if v.get("type").and_then(|x| x.as_str()) == Some("turn_context") {
        if let Some(m) = v.pointer("/payload/model").and_then(|x| x.as_str()) {
            out.push(mk(Kind::Session {
                title: None,
                title_rank: 0,
                cwd: None,
                model: Some(m.to_string()),
                effort: v
                    .pointer("/payload/effort")
                    .and_then(|x| x.as_str())
                    .map(|x| x.to_string()),
            }));
        }
        return out;
    }

    let payload = v.get("payload").unwrap_or(&Value::Null);
    match payload.get("type").and_then(|x| x.as_str()).unwrap_or("") {
        "user_message" => {
            if let Some(t) = s(payload, "message") {
                // Codex replays context blocks as user messages; those are
                // XML-ish preambles, not something the user typed.
                if !t.trim_start().starts_with('<') {
                    out.push(mk(Kind::Prompt {
                        text: one_line(&t, 160),
                    }));
                }
            }
        }
        "task_started" => {
            out.push(mk(Kind::Prompt {
                // No text: this only asserts the turn is running. An empty
                // prompt would blank the label, so carry the marker instead.
                text: String::new(),
            }));
        }
        "task_complete" => {
            // Codex is the easy side of this: the completion record carries the
            // final message in full, and the preview was simply thrown away
            // afterwards. Both spellings come from the one field.
            let full = s(payload, "last_agent_message");
            out.push(mk(Kind::TurnEnd {
                duration_ms: payload.get("duration_ms").and_then(|x| x.as_u64()),
                result: full.as_deref().map(|t| one_line(t, 160)),
                result_full: full,
            }));
        }
        "token_count" => {
            let at = |base: &str, k: &str| {
                payload
                    .pointer(&format!("/info/{base}/{k}"))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0)
            };
            // `total_token_usage` is a running total across the session;
            // `last_token_usage` describes only the most recent request, which
            // is what actually indicates current context occupancy.
            let output = at("total_token_usage", "output_tokens");
            let context = at("last_token_usage", "input_tokens")
                + at("last_token_usage", "cached_input_tokens");
            if output > 0 || context > 0 {
                out.push(mk(Kind::Tokens {
                    // Codex states its window; nothing is assumed from the
                    // model name.
                    limit: payload
                        .pointer("/info/model_context_window")
                        .and_then(|x| x.as_u64()),
                    output,
                    output_cumulative: true,
                    context,
                }));
            }
        }
        "item_completed" => {
            if let Some(kind) = outcome_of(payload, None) {
                out.push(mk(kind));
            }
        }
        _ => {
            if let Some(name) = tool_of(payload) {
                out.push(mk(Kind::Tool { name }));
            }
        }
    }
    out
}

/// What a finished item did, for the two item types whose records say:
/// `CommandExecution` (a shell command and its status) and `FileChange` (an
/// applied patch, with a unified diff per file). Other items — reasoning,
/// messages, agent orchestration — have no outcome worth counting.
fn outcome_of(payload: &Value, child: Option<&str>) -> Option<Kind> {
    let item = payload.get("item")?;
    let status = item.get("status").and_then(|x| x.as_str()).unwrap_or("");
    let ok = match status {
        "completed" => true,
        "failed" | "declined" => false,
        // In progress or unknown: not an outcome yet.
        _ => return None,
    };
    let (tool, edits) = match item.get("type").and_then(|x| x.as_str())? {
        "CommandExecution" => ("exec", Vec::new()),
        "FileChange" => {
            let edits = if ok {
                item.get("changes")
                    .and_then(|c| c.as_object())
                    .map(|c| {
                        c.iter()
                            .map(|(path, ch)| {
                                match ch.get("unified_diff").and_then(|d| d.as_str()) {
                                    Some(d) => Edit::from_diff_lines(path, d.lines()),
                                    None => Edit {
                                        path: path.clone(),
                                        added: None,
                                        removed: None,
                                    },
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            ("apply_patch", edits)
        }
        _ => return None,
    };
    Some(Kind::Outcome {
        child: child.map(str::to_string),
        id: s(item, "id"),
        tool: Some(tool.to_string()),
        ok,
        edits,
    })
}
