//! OpenCode's summary report → one replacing event.
//!
//! OpenCode keeps its sessions in a database behind a password-protected
//! service, so agentbus reads nothing of its own. Instead the TUI plugin
//! (`integrations/opencode.js`), which is already connected and knows its
//! pane, sends a small summary of the session family it is showing: identity,
//! tokens, the context window OpenCode states for the model, the current
//! turn's tool outcomes and edits, and its child sessions (OpenCode's
//! subagents).
//!
//! Each report describes the pane *now* and replaces the last one wholesale.
//! A TUI can switch to another session at any time; merging would leave the
//! previous session's subagents and edits attached to the new one.

use crate::event::{one_line, Failure, FileWork, Kind, SubState, Work};
use serde_json::Value;

/// Everything one report says. `None` means the plugin could not tell, which
/// publishes as unknown rather than zero.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub title: String,
    pub cwd: String,
    pub model: String,
    pub effort: String,
    pub output: u64,
    pub context: u64,
    pub limit: Option<u64>,
    pub tools: u64,
    pub last_tool: String,
    pub turn_started: u64,
    /// When the whole family last went idle; zero when it is not or unknown.
    pub idle_since: u64,
    pub work: Option<Work>,
    pub subagents: Vec<(String, SubState)>,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(|x| x.as_u64()).unwrap_or(0)
}

/// Bounds mirror the fold's own, so a report can never hold more than a
/// transcript-derived session would.
fn work(v: &Value) -> Option<Work> {
    let w = v.as_object()?;
    let mut out = Work::default();
    out.ok = n(v, "ok");
    out.failed = n(v, "failed");
    out.streak = n(v, "failure_streak");
    out.truncated = w
        .get("files_truncated")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    out.progress_at = n(v, "progress_at");
    for f in v
        .get("failures")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
        .take(crate::event::MAX_FAILURES)
    {
        out.failures.push_back(Failure {
            tool: one_line(&s(f, "tool"), 40),
            at: n(f, "at"),
        });
    }
    for f in v
        .get("files")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        let path = s(f, "path");
        if path.is_empty() {
            continue;
        }
        if out.files.len() >= crate::event::MAX_EDITED_FILES {
            out.truncated = true;
            break;
        }
        out.files.insert(
            path,
            FileWork {
                added: f.get("added").and_then(|x| x.as_u64()),
                removed: f.get("removed").and_then(|x| x.as_u64()),
                edits: n(f, "edits").max(1),
                at: n(f, "at"),
            },
        );
    }
    Some(out)
}

pub fn summary(r: &Value) -> Summary {
    let tokens = r.get("tokens").cloned().unwrap_or(Value::Null);
    Summary {
        title: one_line(&s(r, "title"), 160),
        cwd: s(r, "cwd"),
        model: s(r, "model"),
        effort: s(r, "effort"),
        output: n(&tokens, "output"),
        context: n(&tokens, "context"),
        limit: tokens
            .get("context_limit")
            .and_then(|x| x.as_u64())
            .filter(|l| *l > 0),
        tools: n(r, "tools"),
        last_tool: one_line(&s(r, "last_tool"), 40),
        turn_started: n(r, "turn_started"),
        idle_since: n(r, "idle_since"),
        work: r.get("work").and_then(work),
        subagents: r
            .get("subagents")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
            .take(32)
            .filter_map(|c| {
                let id = s(c, "id");
                if id.is_empty() {
                    return None;
                }
                let done = s(c, "state") == "done";
                Some((
                    id,
                    SubState {
                        agent_type: one_line(&s(c, "agent_type"), 40),
                        description: one_line(&s(c, "description"), 160),
                        state: if done { "done" } else { "working" }.into(),
                        model: s(c, "model"),
                        effort: s(c, "effort"),
                        started: n(c, "started"),
                        tools: n(c, "tools"),
                        last_tool: one_line(&s(c, "last_tool"), 40),
                        // Its own session's calls, which the parent's summary
                        // does not also count.
                        work: c.get("work").and_then(work),
                        ..Default::default()
                    },
                ))
            })
            .collect(),
    }
}

pub fn kind(r: &Value) -> Kind {
    Kind::Summary(Box::new(summary(r)))
}

/// A subagent's own work, from `hook opencode-child`.
pub fn child_kind(r: &Value) -> Option<Kind> {
    let id = s(r, "id");
    if id.is_empty() {
        return None;
    }
    let w = r.get("work").and_then(work).map(Box::new);
    let result = one_line(&s(r, "result"), 160);
    if w.is_none() && result.is_empty() {
        return None;
    }
    Some(Kind::SubWork {
        id,
        tools: n(r, "tools"),
        last_tool: one_line(&s(r, "last_tool"), 40),
        result,
        work: w,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, Snapshot};
    use serde_json::json;

    fn apply(snap: &mut Snapshot, r: Value) {
        snap.apply(&Event {
            ts: String::new(),
            source: "hook",
            session: "pane:zellij/main/7".into(),
            kind: kind(&r),
        });
    }

    fn report() -> Value {
        json!({
            "title": "Tern features", "cwd": "/w/herd", "model": "opus", "effort": "medium",
            "tokens": {"output": 1500, "context": 168000, "context_limit": 432000},
            "tools": 12, "last_tool": "shell", "turn_started": 1000,
            "work": {"ok": 11, "failed": 1, "failure_streak": 0,
                     "failures": [{"tool": "shell", "at": 1010}],
                     "files": [{"path": "/w/herd/src/a.rs", "added": 3, "removed": 1, "edits": 2, "at": 1020}],
                     "files_truncated": false, "progress_at": 1020},
            "subagents": [
                {"id": "ses_kid1", "agent_type": "general", "description": "Port the parser",
                 "state": "working", "model": "gpt-6.2-sol", "started": 1005,
                 "tools": 3, "last_tool": "shell",
                 "work": {"ok": 1, "failed": 2, "failure_streak": 2,
                          "files": [{"path": "/w/herd/src/parser.rs", "added": 7, "removed": 2, "at": 1030}]}},
                {"id": "ses_kid2", "agent_type": "explore", "description": "Find callers", "state": "done"}
            ]
        })
    }

    #[test]
    fn a_report_fills_identity_tokens_work_and_subagents() {
        let mut snap = Snapshot::default();
        apply(&mut snap, report());
        let s = &snap.sessions["pane:zellij/main/7"];
        assert_eq!(
            (s.title.as_str(), s.model.as_str(), s.effort.as_str()),
            ("Tern features", "opus", "medium")
        );
        assert_eq!(
            (s.tokens_out, s.context, s.context_limit),
            (1500, 168000, 432000)
        );
        assert_eq!(
            (s.tool_calls, s.last_tool.as_str(), s.turn_started),
            (12, "shell", 1000)
        );
        let w = s.work.as_ref().unwrap();
        assert_eq!(
            (w.ok, w.failed, w.files["/w/herd/src/a.rs"].added),
            (11, 1, Some(3))
        );
        assert_eq!(s.subagents.len(), 2);
        assert_eq!(s.subagents["ses_kid1"].state, "working");
        assert!(s.subagents["ses_kid2"].done_since.is_some());
        let kid = &s.subagents["ses_kid1"];
        assert_eq!((kid.tools, kid.last_tool.as_str()), (3, "shell"));
        let kw = kid.work.as_ref().expect("its own work");
        assert_eq!((kw.ok, kw.failed, kw.streak), (1, 2, 2));
        assert_eq!(kw.files["/w/herd/src/parser.rs"].added, Some(7));
        assert!(
            !w.files.contains_key("/w/herd/src/parser.rs"),
            "not also the parent's"
        );
        assert!(s.subagents["ses_kid2"].work.is_none(), "unknown, not zero");
        let j = snap.to_json();
        assert_eq!(j["sessions"][0]["tokens"]["context_limit"], json!(432000));
        assert_eq!(j["sessions"][0]["subagents"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn opencodes_own_idle_time_beats_when_we_heard() {
        let mut snap = Snapshot::default();
        let state = |snap: &mut Snapshot, st: &str| {
            snap.apply(&Event {
                ts: "2026-12-21T00:00:00Z".into(),
                source: "hook",
                session: "pane:zellij/main/7".into(),
                kind: Kind::Reported {
                    state: st.into(),
                    detail: String::new(),
                },
            })
        };
        state(&mut snap, "idle");
        apply(&mut snap, json!({"title": "x", "idle_since": 1000}));
        assert_eq!(snap.sessions["pane:zellij/main/7"].state_since, 1000);
        // A summary that lags behind a new turn must not backdate it.
        state(&mut snap, "working");
        let working = snap.sessions["pane:zellij/main/7"].state_since;
        apply(&mut snap, json!({"title": "x", "idle_since": 1000}));
        assert_eq!(snap.sessions["pane:zellij/main/7"].state_since, working);
    }

    #[test]
    fn switching_sessions_replaces_rather_than_merges() {
        let mut snap = Snapshot::default();
        apply(&mut snap, report());
        apply(
            &mut snap,
            json!({"title": "Other", "model": "gpt-6.3-astra", "tokens": {"output": 9},
                   "subagents": [], "work": null}),
        );
        let s = &snap.sessions["pane:zellij/main/7"];
        assert_eq!(s.title, "Other");
        assert!(
            s.subagents.is_empty(),
            "the old session's children are gone"
        );
        assert!(s.work.is_none(), "unknown, not the old session's edits");
        assert_eq!(s.context_limit, 0);
        assert_eq!(s.effort, "");
    }

    #[test]
    fn a_finished_subagent_keeps_its_finish_time_across_reports() {
        let mut snap = Snapshot::default();
        apply(&mut snap, report());
        let first = snap.sessions["pane:zellij/main/7"].subagents["ses_kid2"].done_since;
        apply(&mut snap, report());
        assert_eq!(
            snap.sessions["pane:zellij/main/7"].subagents["ses_kid2"].done_since,
            first
        );
    }

    fn child(snap: &mut Snapshot, r: Value) {
        snap.apply(&Event {
            ts: String::new(),
            source: "hook",
            session: "pane:zellij/main/7".into(),
            kind: child_kind(&r).unwrap(),
        });
    }

    #[test]
    fn a_subagents_own_report_survives_the_next_summary() {
        let mut snap = Snapshot::default();
        apply(&mut snap, report());
        child(
            &mut snap,
            json!({"id": "ses_kid2", "tools": 5, "last_tool": "patch",
                   "work": {"ok": 5, "files": [{"path": "/w/herd/b.rs", "added": 1, "removed": 0}]}}),
        );
        apply(&mut snap, report());
        let kid = &snap.sessions["pane:zellij/main/7"].subagents["ses_kid2"];
        assert_eq!(
            kid.work.as_ref().unwrap().files["/w/herd/b.rs"].added,
            Some(1)
        );
        assert_eq!(kid.tools, 5);
    }

    #[test]
    fn a_subagents_report_before_it_is_listed_waits_for_the_listing() {
        let mut snap = Snapshot::default();
        child(&mut snap, json!({"id": "ses_kid2", "work": {"ok": 2}}));
        assert!(
            snap.sessions["pane:zellij/main/7"].subagents.is_empty(),
            "no nameless row"
        );
        apply(&mut snap, report());
        let kid = &snap.sessions["pane:zellij/main/7"].subagents["ses_kid2"];
        assert_eq!(kid.work.as_ref().unwrap().ok, 2);
        assert!(snap.sessions["pane:zellij/main/7"].pending_work.is_empty());
    }

    #[test]
    fn a_finished_subagents_result_is_kept() {
        let mut snap = Snapshot::default();
        apply(&mut snap, report());
        child(
            &mut snap,
            json!({"id": "ses_kid2", "result": "Found 3 callers\nin two files", "work": null}),
        );
        apply(&mut snap, report());
        let kid = &snap.sessions["pane:zellij/main/7"].subagents["ses_kid2"];
        assert_eq!(kid.result, "Found 3 callers in two files");
        assert!(
            kid.work.is_none(),
            "a result alone says nothing about the calls"
        );
        let j = snap.to_json();
        let subs = j["sessions"][0]["subagents"].as_array().unwrap();
        assert!(subs
            .iter()
            .any(|x| x["result"] == "Found 3 callers in two files"));
        // A follow-up turn with no answer yet clears the old one.
        child(
            &mut snap,
            json!({"id": "ses_kid2", "work": {"ok": 1}, "result": ""}),
        );
        apply(&mut snap, report());
        assert_eq!(
            snap.sessions["pane:zellij/main/7"].subagents["ses_kid2"].result,
            ""
        );
    }

    #[test]
    fn a_subagent_dropped_from_the_summary_takes_its_work_with_it() {
        let mut snap = Snapshot::default();
        apply(&mut snap, report());
        child(&mut snap, json!({"id": "ses_kid2", "work": {"ok": 2}}));
        apply(&mut snap, json!({"title": "x", "subagents": []}));
        apply(&mut snap, report());
        assert!(snap.sessions["pane:zellij/main/7"].subagents["ses_kid2"]
            .work
            .is_none());
    }

    #[test]
    fn oversized_and_hostile_fields_are_bounded() {
        let files: Vec<Value> = (0..200)
            .map(|i| json!({"path": format!("/w/f{i}"), "added": 1, "removed": 0}))
            .collect();
        let mut snap = Snapshot::default();
        apply(
            &mut snap,
            json!({"title": "a\u{1b}[2Jb\nc", "work": {"ok": 1, "files": files}}),
        );
        let s = &snap.sessions["pane:zellij/main/7"];
        assert!(!s.title.contains('\n'));
        let w = s.work.as_ref().unwrap();
        assert_eq!(w.files.len(), crate::event::MAX_EDITED_FILES);
        assert!(w.truncated);
    }
}
