//! Replays of redacted transcript records through the readers and the fold,
//! for per-turn tool outcomes and edits (`work` in the snapshot).
//!
//! The record shapes are cut down from real Claude Code 2.1 transcripts and
//! Codex 0.179 rollouts: ids, paths and diff text replaced, structure kept.

use crate::event::{Event, Snapshot, MAX_EDITED_FILES};
use crate::{claude, codex};
use serde_json::{json, Value};

const T0: &str = "2026-12-20T10:00:00.000Z";
const T1: &str = "2026-12-20T10:00:05.000Z";
const T2: &str = "2026-12-20T10:00:09.000Z";

fn claude_prompt(session: &str, ts: &str, text: &str) -> Value {
    json!({"type": "user", "sessionId": session, "timestamp": ts,
           "message": {"role": "user", "content": text}})
}

fn claude_call(session: &str, ts: &str, id: &str, name: &str) -> Value {
    json!({"type": "assistant", "sessionId": session, "timestamp": ts, "cwd": "/w/a",
           "message": {"model": "claude-opus-5-5", "content": [
               {"type": "tool_use", "id": id, "name": name, "input": {"file_path": "/w/a/x.rs"}}]}})
}

fn claude_result(session: &str, ts: &str, id: &str, error: bool, tur: Value) -> Value {
    json!({"type": "user", "sessionId": session, "timestamp": ts,
           "message": {"role": "user", "content": [
               {"type": "tool_result", "tool_use_id": id, "is_error": if error { json!(true) } else { Value::Null },
                "content": "redacted"}]},
           "toolUseResult": tur})
}

fn patch(path: &str) -> Value {
    json!({"filePath": path, "type": "update", "structuredPatch": [
        {"oldStart": 1, "oldLines": 3, "newStart": 1, "newLines": 4,
         "lines": [" a", "-b", "+c", "+d", " e"]}]})
}

fn fold(records: &[Value]) -> Snapshot {
    let mut turn = claude::Turn::default();
    let mut snap = Snapshot::default();
    for r in records {
        for e in claude::normalize(r, "fallback", &mut turn) {
            snap.apply(&e);
        }
    }
    snap
}

fn fold_events(events: Vec<Event>) -> Snapshot {
    let mut snap = Snapshot::default();
    for e in &events {
        snap.apply(e);
    }
    snap
}

#[test]
fn claude_edit_counts_lines_and_names_the_tool() {
    let snap = fold(&[
        claude_prompt("s", T0, "fix it"),
        claude_call("s", T0, "t1", "Edit"),
        claude_result("s", T1, "t1", false, patch("/w/a/x.rs")),
    ]);
    let w = snap.sessions["s"].work.as_ref().expect("outcomes seen");
    assert_eq!((w.ok, w.failed), (1, 0));
    let f = &w.files["/w/a/x.rs"];
    assert_eq!((f.added, f.removed, f.edits), (Some(2), Some(1), 1));
    assert!(f.at > 0 && w.progress_at == f.at);
}

#[test]
fn claude_new_file_counts_its_lines() {
    let snap = fold(&[
        claude_prompt("s", T0, "write"),
        claude_call("s", T0, "t1", "Write"),
        claude_result(
            "s",
            T1,
            "t1",
            false,
            json!({"filePath": "/w/a/new.py", "type": "create", "content": "a\nb\nc\n", "structuredPatch": []}),
        ),
    ]);
    let f = &snap.sessions["s"].work.as_ref().unwrap().files["/w/a/new.py"];
    assert_eq!((f.added, f.removed), (Some(3), Some(0)));
}

#[test]
fn claude_failures_are_counted_with_their_tool_and_never_edit() {
    let snap = fold(&[
        claude_prompt("s", T0, "go"),
        claude_call("s", T0, "t1", "Bash"),
        claude_result("s", T1, "t1", true, json!("Error: exit 1")),
        claude_call("s", T1, "t2", "Edit"),
        claude_result("s", T2, "t2", true, patch("/w/a/x.rs")),
    ]);
    let w = snap.sessions["s"].work.as_ref().unwrap();
    assert_eq!((w.ok, w.failed, w.streak), (0, 2, 2));
    assert_eq!(w.failures[0].tool, "Bash");
    assert!(w.files.is_empty(), "a failed write changed nothing");
}

#[test]
fn a_success_ends_the_failure_streak() {
    let snap = fold(&[
        claude_prompt("s", T0, "go"),
        claude_call("s", T0, "t1", "Bash"),
        claude_result("s", T1, "t1", true, json!("x")),
        claude_call("s", T1, "t2", "Bash"),
        claude_result("s", T2, "t2", false, json!("ok")),
    ]);
    let w = snap.sessions["s"].work.as_ref().unwrap();
    assert_eq!((w.failed, w.streak), (1, 0));
}

#[test]
fn a_record_read_twice_counts_once() {
    let r = claude_result("s", T1, "t1", false, patch("/w/a/x.rs"));
    let snap = fold(&[
        claude_prompt("s", T0, "go"),
        claude_call("s", T0, "t1", "Edit"),
        r.clone(),
        r,
    ]);
    let w = snap.sessions["s"].work.as_ref().unwrap();
    assert_eq!(w.ok, 1);
    assert_eq!(w.files["/w/a/x.rs"].edits, 1);
}

#[test]
fn a_new_turn_starts_from_known_zero_and_unknown_stays_unknown() {
    let snap = fold(&[claude_prompt("quiet", T0, "hello")]);
    assert!(
        snap.sessions["quiet"].work.is_none(),
        "no outcome yet: unknown"
    );
    assert!(snap.to_json()["sessions"][0].get("work").is_none());

    let snap = fold(&[
        claude_prompt("s", T0, "one"),
        claude_call("s", T0, "t1", "Edit"),
        claude_result("s", T1, "t1", false, patch("/w/a/x.rs")),
        claude_prompt("s", T2, "two"),
    ]);
    let s = &snap.sessions["s"];
    assert_eq!(s.turn, 2);
    let w = s.work.as_ref().expect("known, and empty");
    assert_eq!((w.ok, w.files.len()), (0, 0));
}

#[test]
fn two_agents_in_one_checkout_keep_their_own_edits() {
    let snap = fold(&[
        claude_prompt("a", T0, "x"),
        claude_call("a", T0, "a1", "Edit"),
        claude_result("a", T1, "a1", false, patch("/w/a/shared.rs")),
        claude_prompt("b", T0, "y"),
        claude_call("b", T0, "b1", "Edit"),
        claude_result("b", T2, "b1", false, patch("/w/a/shared.rs")),
        claude_call("b", T2, "b2", "Edit"),
        claude_result("b", T2, "b2", false, patch("/w/a/other.rs")),
    ]);
    let a = snap.sessions["a"].work.as_ref().unwrap();
    let b = snap.sessions["b"].work.as_ref().unwrap();
    assert_eq!(a.files.keys().collect::<Vec<_>>(), ["/w/a/shared.rs"]);
    assert_eq!(b.files.len(), 2);
}

#[test]
fn a_subagents_work_is_its_own_and_not_its_parents() {
    let r = claude_result("ignored", T1, "c1", false, patch("/w/a/sub.rs"));
    let events = claude::normalize_subagent(&r, "parent", "agent1", "explore", "look");
    let snap = fold_events(events);
    let p = &snap.sessions["parent"];
    assert!(p.work.is_none(), "the parent did nothing itself");
    let w = p.subagents["agent1"].work.as_ref().unwrap();
    assert_eq!(w.files["/w/a/sub.rs"].added, Some(2));
    // Still dated, as every subagent record must be.
    assert!(p.subagents["agent1"].started > 0);
}

#[test]
fn edited_files_are_capped_and_say_so() {
    let mut records = vec![claude_prompt("s", T0, "many")];
    for n in 0..MAX_EDITED_FILES + 3 {
        let id = format!("t{n}");
        records.push(claude_call("s", T0, &id, "Edit"));
        records.push(claude_result(
            "s",
            T1,
            &id,
            false,
            patch(&format!("/w/a/f{n}.rs")),
        ));
    }
    let snap = fold(&records);
    let w = snap.sessions["s"].work.as_ref().unwrap();
    assert_eq!(w.files.len(), MAX_EDITED_FILES);
    assert!(w.truncated);
    assert_eq!(
        w.ok as usize,
        MAX_EDITED_FILES + 3,
        "every call still counts"
    );
    let j = &snap.to_json()["sessions"][0]["work"];
    assert_eq!(j["files_truncated"], json!(true));
}

#[test]
fn nothing_but_paths_and_counts_reach_the_snapshot() {
    let snap = fold(&[
        claude_prompt("s", T0, "secret prompt text"),
        claude_call("s", T0, "t1", "Edit"),
        claude_result("s", T1, "t1", false, patch("/w/a/x.rs")),
    ]);
    let work = snap.to_json()["sessions"][0]["work"].to_string();
    assert!(!work.contains("secret") && !work.contains("redacted") && !work.contains("+c"));
}

fn codex_item(ts: &str, item: Value) -> Value {
    json!({"timestamp": ts, "type": "event_msg",
           "payload": {"type": "item_completed", "session_id": "cx", "turn_id": "turn1", "item": item}})
}

#[test]
fn codex_file_change_and_failed_command() {
    let records = [
        codex_item(
            T1,
            json!({"type": "FileChange", "id": "fc1", "status": "completed", "changes": {
            "/w/b/lib.rs": {"type": "update", "unified_diff": "@@ -1 +1,2 @@\n-old\n+new\n+more\n", "move_path": null},
            "/w/b/gone.rs": {"type": "delete"}}}),
        ),
        codex_item(
            T2,
            json!({"type": "CommandExecution", "id": "ex1", "status": "failed", "exit_code": 1,
            "command": ["bash", "-lc", "cargo test"]}),
        ),
        codex_item(
            T2,
            json!({"type": "CommandExecution", "id": "ex2", "status": "in_progress"}),
        ),
        codex_item(
            T2,
            json!({"type": "Reasoning", "id": "r1", "status": "completed"}),
        ),
    ];
    let events: Vec<Event> = records
        .iter()
        .flat_map(|r| codex::normalize(r, "cx"))
        .collect();
    let snap = fold_events(events);
    let w = snap.sessions["cx"].work.as_ref().unwrap();
    assert_eq!((w.ok, w.failed), (1, 1));
    assert_eq!(w.failures[0].tool, "exec");
    let lib = &w.files["/w/b/lib.rs"];
    assert_eq!((lib.added, lib.removed), (Some(2), Some(1)));
    // Changed, but the record does not say by how much.
    assert_eq!(w.files["/w/b/gone.rs"].added, None);
    let j = snap.to_json().to_string();
    assert!(!j.contains("cargo test"), "command text never published");
}

#[test]
fn codex_subagent_items_are_the_childs() {
    let r = codex_item(
        T1,
        json!({"type": "FileChange", "id": "fc9", "status": "completed",
        "changes": {"/w/b/x.rs": {"type": "add", "unified_diff": "+a\n"}}}),
    );
    let snap = fold_events(codex::normalize_subagent(&r, "parent", "kid", "worker"));
    let p = &snap.sessions["parent"];
    assert!(p.work.is_none());
    assert_eq!(p.subagents["kid"].work.as_ref().unwrap().ok, 1);
}

#[test]
fn codex_reports_its_context_window() {
    let r = json!({"timestamp": T1, "type": "event_msg", "payload": {"type": "token_count", "info": {
        "model_context_window": 475000,
        "total_token_usage": {"output_tokens": 10},
        "last_token_usage": {"input_tokens": 1000, "cached_input_tokens": 500}}}});
    let snap = fold_events(codex::normalize(&r, "cx"));
    assert_eq!(snap.sessions["cx"].context_limit, 475000);
    assert_eq!(
        snap.to_json()["sessions"][0]["tokens"]["context_limit"],
        json!(475000)
    );
}

#[test]
fn claude_states_no_context_window() {
    let snap = fold(&[claude_prompt("s", T0, "x")]);
    assert!(snap.to_json()["sessions"][0]["tokens"]
        .get("context_limit")
        .is_none());
}
