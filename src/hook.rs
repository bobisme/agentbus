//! `agentbus hook <event>` — the publisher side, invoked by agents directly.
//!
//! This replaces a set of shell hooks. Those needed `jq` and `zellij` on PATH
//! and silently did nothing when either was missing, spawned several processes
//! per invocation, and forked a background poller to chase a file that the
//! observer already reads. A hook fires on every prompt and every subagent, so
//! that cost is paid constantly.
//!
//! Hooks publish onto the bus; they never talk to zellij. Each invocation writes
//! one unique temporary file and atomically renames it ready. The observer then
//! drains two logical destinations with different truth semantics:
//!
//!   register.jsonl — idempotent facts (this session lives in this pane),
//!                    the newest per session winning, and compacted to it.
//!   inbox.jsonl    — retained events (a subagent started), bounded and tailed
//!                    like a transcript.
//!
//! Every path exits 0. A monitoring hook must never be able to wedge an agent.

use crate::journal::{Follower, DRIFT};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bound for one atomic spool record and the legacy append fallback.
const ATOMIC_LIMIT: usize = 4096;
const JOURNAL_MAX_RECORDS: usize = 10_000;
const JOURNAL_MAX_BYTES: usize = 64 * 1024 * 1024;
const JOURNAL_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;
static SPOOL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub fn run(args: &[String], register: &Path, inbox: &Path, spool: &Path) {
    let event = args.first().map(|s| s.as_str()).unwrap_or("");

    // Only read stdin when it is a pipe. An agent delivering a hook payload
    // always closes its end, so the read terminates — but a caller that simply
    // spawns this command inherits its own stdin, and if that is the terminal
    // the read never ends. Two things then go wrong at once: the caller waits
    // forever on a command that cannot finish, and this process sits consuming
    // the user's keystrokes from under the TUI they are typing into.
    let mut raw = String::new();
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().read_to_string(&mut raw);
    }
    let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);

    match event {
        "register" => register_session(&payload, register, inbox, spool),
        "turn-end" => turn_end(&payload, inbox, spool),
        "subagent" => subagent(&payload, args.get(1).map(|s| s.as_str()), inbox, spool),
        "opencode" => summary(&payload, "opencode", inbox, spool),
        "opencode-child" => summary(&payload, "opencode_child", inbox, spool),
        "state" => state(
            &payload,
            args.get(1).map(|s| s.as_str()),
            args.get(2),
            inbox,
            spool,
        ),
        _ => {}
    }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

/// The first of several spellings a payload might use for the same thing.
///
/// Claude and Codex agree on snake_case; agy encodes its payloads with protojson
/// and so spells everything camelCase — `conversationId`, `transcriptPath`. The
/// alternative is a per-agent hook binary, which is what having one normalised
/// bus is meant to avoid.
fn first(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        let got = s(v, k);
        if !got.is_empty() {
            return got;
        }
    }
    String::new()
}

const SESSION_KEYS: &[&str] = &["session_id", "conversationId", "conversation_id"];
const TRANSCRIPT_KEYS: &[&str] = &["transcript_path", "transcriptPath"];

/// The working directory a payload reports, if it reports one.
///
/// agy sends `workspacePaths`, an array — an agy session can have several
/// directories added to it. The first is the one it was started in, which is
/// what corresponds to every other agent's single cwd.
fn cwd_of(v: &Value) -> String {
    let direct = first(v, &["cwd", "workingDirectory"]);
    if !direct.is_empty() {
        return direct;
    }
    v.get("workspacePaths")
        .and_then(|x| x.as_array())
        .and_then(|a| a.first())
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_default()
}

/// Where this process is running, as (multiplexer, session, pane).
///
/// Every multiplexer exports its own pane identity, so the same walk works for
/// all of them and a subscriber can ask for the one it renders. Empty pane means
/// "not in one" — a bare terminal, a CI job, a PTY runtime nobody here has heard
/// of. That is reported as an empty location rather than guessed at: a
/// subscriber already has to handle one, since a location is cleared the moment
/// its binding goes stale.
fn location() -> (&'static str, String, String) {
    let zellij = env("ZELLIJ_PANE_ID");
    if !zellij.is_empty() {
        return ("zellij", env("ZELLIJ_SESSION_NAME"), zellij);
    }
    let tmux = env("TMUX_PANE");
    if !tmux.is_empty() {
        // TMUX is "<socket>,<pid>,<session>"; the last field is the session.
        let sess = env("TMUX")
            .rsplit(',')
            .next()
            .unwrap_or_default()
            .to_string();
        return ("tmux", sess, tmux);
    }
    let wezterm = env("WEZTERM_PANE");
    if !wezterm.is_empty() {
        return ("wezterm", String::new(), wezterm);
    }
    let kitty = env("KITTY_WINDOW_ID");
    if !kitty.is_empty() {
        return ("kitty", String::new(), kitty);
    }
    ("", String::new(), String::new())
}

/// Collapse to one line and clamp, so the record stays atomically appendable
/// and cannot corrupt the lines around it. Control characters are removed
/// rather than escaped: this text ends up rendered in a terminal pane.
fn clean(v: &str, max: usize) -> String {
    let out: String = v
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.chars().count() > max {
        out.chars().take(max).collect()
    } else {
        out
    }
}

fn append_legacy(path: &Path, line: &str) {
    if line.len() > ATOMIC_LIMIT {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn enqueue(spool: &Path, channel: &str, payload: Value) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let sequence = SPOOL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let id = format!(
        "{:020}-{:09}-{:010}-{sequence:06}",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id()
    );
    let record = json!({
        "version": 1,
        "id": id,
        "channel": channel,
        "queued_at": now.as_secs(),
        "payload": payload,
    });
    let text = record.to_string();
    if text.len() > ATOMIC_LIMIT || std::fs::create_dir_all(spool).is_err() {
        return false;
    }
    let tmp = spool.join(format!("{id}.tmp"));
    let ready = spool.join(format!("{id}.ready"));
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
    else {
        return false;
    };
    if file.write_all(text.as_bytes()).is_err() {
        return false;
    }
    drop(file);
    std::fs::rename(tmp, ready).is_ok()
}

fn publish(spool: &Path, channel: &str, legacy: &Path, mut payload: Value) {
    // When it was said. The journal is replayed on every restart, and an
    // undated report would make each state look as old as the restart.
    if let Some(o) = payload.as_object_mut() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        o.insert("at".into(), json!(now.as_secs()));
    }
    if !enqueue(spool, channel, payload.clone()) {
        append_legacy(legacy, &payload.to_string());
    }
}

/// /proc/<pid>/stat's comm field can contain spaces and parens, so fields
/// cannot be counted from the left; everything after the last ')' is fixed.
fn ppid_of(pid: u32) -> Option<u32> {
    let txt = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = txt.rsplit_once(')')?.1;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Field 22 of /proc/<pid>/stat: the process start time, in clock ticks since
/// boot. Pairing it with the pid makes the identity exact — a recycled pid
/// cannot have the same start time — and unlike /proc/<pid>/environ it is
/// world-readable, so a daemon can check it. environ requires ptrace access,
/// which under ptrace_scope=1 only a descendant of the agent has.
fn starttime(pid: u32) -> u64 {
    let Ok(txt) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return 0;
    };
    // comm can contain spaces and parens, so count fields only after the last
    // ')': what follows is state, ppid, ... and start time is the 20th of those.
    txt.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn cmdline(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
        .unwrap_or_default()
}

/// The process a hook ran under.
#[derive(Debug, PartialEq, Eq)]
enum Agent {
    /// The agent process itself, one per session.
    Own(u32),
    /// A process serving many sessions at once: codex's app-server, which
    /// since 0.159 runs every TUI's turns (and so its hooks) in one shared
    /// daemon. Its pid names no session, so it is recorded as the host and
    /// the session is bound to a client later, by `query`.
    Host(u32),
    Unknown,
}

/// Walk up to the agent process itself. Recording its pid, paired with its
/// start time, is what lets the observer decide staleness exactly — the mapping
/// holds while that exact process lives — rather than with a timeout.
fn agent_pid() -> Agent {
    let mut pid = std::os::unix::process::parent_id();
    let mut ancestry = Vec::new();
    for _ in 0..8 {
        let c = cmdline(pid);
        if c.is_empty() {
            break;
        }
        ancestry.push((pid, c));
        match ppid_of(pid) {
            Some(p) if p != 0 && p != pid => pid = p,
            _ => break,
        }
    }
    classify(&ancestry)
}

/// The first agent in a hook's ancestry, nearest first.
///
/// A host ends the walk rather than being stepped over. Whatever is above
/// the daemon is the TUI that happened to start it, which is one client of
/// many and usually not the one whose turn this is (bn-3c9).
fn classify(ancestry: &[(u32, String)]) -> Agent {
    for (pid, c) in ancestry {
        let names_agent = ["claude", "codex", "opencode", "agy"]
            .iter()
            .any(|n| c.contains(n))
            || is_pi(c);
        // Skip our own command line, which names an agent only because this
        // binary is invoked from an agent's hook configuration.
        if !names_agent || c.contains("agentbus") {
            continue;
        }
        if c.contains("codex") && c.split(' ').any(|arg| arg == "app-server") {
            return Agent::Host(*pid);
        }
        return Agent::Own(*pid);
    }
    Agent::Unknown
}

/// Whether a command line is pi's.
///
/// By the program's name exactly, not by substring like the others: "pi" is
/// inside `pipewire`, `api`, `spinner`, and a substring test would stop the walk
/// at whichever of those it met first. pi retitles itself, so its cmdline is
/// usually `pi` alone, NUL-padded to the length of the original; launched
/// another way it is the interpreter, then a script whose name is `pi`.
fn is_pi(cmdline: &str) -> bool {
    let named = |arg: &str| Path::new(arg).file_name().is_some_and(|n| n == "pi");
    let mut args = cmdline.split_whitespace();
    match (args.next(), args.next()) {
        (Some(first), _) if named(first) => true,
        (Some(interp), Some(script)) => {
            let runtime = Path::new(interp)
                .file_name()
                .is_some_and(|n| n == "node" || n == "bun");
            runtime && named(script)
        }
        _ => false,
    }
}

fn register_session(p: &Value, register: &Path, inbox: &Path, spool: &Path) {
    // A subagent shares its parent's pane and must not register as a session of
    // its own; it already appears nested under the parent.
    if !s(p, "agent_id").is_empty() {
        return;
    }
    let session = first(p, SESSION_KEYS);
    if session.is_empty() {
        return;
    }
    // Identity a transcript does not carry. agy's records name neither the
    // working directory nor the model, and both are on every hook payload, so
    // reporting them here is the difference between a named session and an
    // anonymous one from its first prompt rather than its first finished turn.
    let (cwd, model) = (cwd_of(p), first(p, &["modelName", "model"]));
    if !cwd.is_empty() || !model.is_empty() {
        publish(
            spool,
            "inbox",
            inbox,
            json!({
                "kind": "session",
                "session": session,
                "cwd": cwd,
                "model": model,
            }),
        );
    }
    // A record is written even with no pane to put in it. Most of what this
    // carries has nothing to do with a multiplexer: pid and start time are an
    // exact process identity — the thing that lets a supervisor say "this
    // session is the agent I spawned" instead of guessing from cwd and timing —
    // and the transcript path is the only route to a session's subagent
    // sidecars. Returning early on an unrecognised host threw all of that away
    // to say nothing more than "I do not know where this is".
    let agent = agent_pid();
    // A host's environment, and so its pane, is inherited from whichever TUI
    // started it, not from the one whose session this is.
    let (mux, mux_session, pane) = match agent {
        Agent::Host(_) => Default::default(),
        _ => location(),
    };
    let mut line = json!({
        "session_id": session,
        "transcript": first(p, TRANSCRIPT_KEYS),
        "mux": mux,
        "mux_session": mux_session,
        "pane": pane,
    });
    let fields = line.as_object_mut().expect("a JSON object");
    match agent {
        Agent::Own(pid) => {
            fields.insert("pid".into(), json!(pid));
            fields.insert("starttime".into(), json!(starttime(pid)));
        }
        Agent::Host(pid) => {
            fields.insert("pid".into(), json!(0));
            fields.insert("starttime".into(), json!(0));
            fields.insert("host_pid".into(), json!(pid));
            fields.insert("host_starttime".into(), json!(starttime(pid)));
            // When this was, in the unit of a process start time. A client
            // that started after it cannot own the session, which is how
            // `query` tells a TUI's session from an older one in the same
            // directory.
            fields.insert(
                "registered_tick".into(),
                json!(starttime(std::process::id())),
            );
        }
        Agent::Unknown => {
            fields.insert("pid".into(), json!(0));
            fields.insert("starttime".into(), json!(0));
        }
    }
    publish(spool, "register", register, line);
}

/// The end of a turn, for a host that writes no record of one.
///
/// agy is the first: its transcript has no turn-end step, and the boundary is
/// not derivable from what it does write — a `PLANNER_RESPONSE` bearing prose
/// and no tool calls, which is agy's own `NO_TOOL_CALL` stop reason, occurs
/// several times per turn as the model narrates between tool batches. Measured
/// on a real conversation: 13 of them across 7 turns.
///
/// The answer is deliberately not carried here. It would have to survive
/// `ATOMIC_LIMIT`, and an over-long line is dropped whole and without complaint,
/// which would lose precisely the answers worth reading. The transcript path
/// goes instead and the observer reads it — it is already tailing that file.
fn turn_end(p: &Value, inbox: &Path, spool: &Path) {
    let session = first(p, SESSION_KEYS);
    if session.is_empty() {
        return;
    }
    let line = json!({
        "kind": "turn_end",
        "session": session,
        // Which transcript rule decides the answer. agy's reporter predates
        // it and sends none, so empty means agy.
        "source": s(p, "source"),
        "transcript": first(p, TRANSCRIPT_KEYS),
        "cwd": cwd_of(p),
        "model": first(p, &["modelName", "model"]),
    });
    publish(spool, "inbox", inbox, line);
}

fn subagent(p: &Value, phase: Option<&str>, inbox: &Path, spool: &Path) {
    let agent_id = s(p, "agent_id");
    let session = s(p, "session_id");
    if agent_id.is_empty() || session.is_empty() {
        return;
    }
    // No description chase here, deliberately. Claude writes the sidecar about a
    // second after this fires; the observer reads that file itself, so waiting
    // would only delay the agent to learn something already being watched.
    let line = json!({
        "kind": "subagent",
        "session": session,
        "agent_id": agent_id,
        "event": if phase == Some("stop") { "stop" } else { "start" },
        "agent_type": s(p, "agent_type"),
        "description": clean(&s(p, "description"), 120),
        "result": clean(&s(p, "last_assistant_message"), 160),
    });
    publish(spool, "inbox", inbox, line);
}

/// Report from an agent whose state cannot be read off disk — currently
/// OpenCode, whose plugin API sees transitions that reach no transcript.
fn state(p: &Value, st: Option<&str>, detail: Option<&String>, inbox: &Path, spool: &Path) {
    let Some(st) = st else { return };
    // A host's pane is not this session's; see `register_session`.
    let (pid, (mux, mux_session, pane)) = match agent_pid() {
        Agent::Own(pid) => (pid, location()),
        Agent::Host(_) => (0, Default::default()),
        Agent::Unknown => (0, location()),
    };
    // Such an agent has no transcript and therefore no session id of its own.
    // Synthesising one from the pane keeps it a first-class row without
    // pretending it was observed — but that needs a pane to name it after, so a
    // report carrying neither is about nothing and is the one case dropped.
    // A report that names its session stands on its own, pane or no pane:
    // "blocked" reaches no transcript, so this is the only way it is ever heard.
    let session = match s(p, "session_id") {
        x if !x.is_empty() => x,
        _ if pane.is_empty() => return,
        _ => format!("pane:{mux}/{mux_session}/{pane}"),
    };
    let line = json!({
        "kind": "state",
        "session": session,
        "state": st,
        "detail": clean(detail.map(|d| d.as_str()).unwrap_or(""), 60),
        "mux": mux,
        "mux_session": mux_session,
        "pane": pane,
        "pid": pid,
        "starttime": starttime(pid),
    });
    publish(spool, "inbox", inbox, line);
}

/// OpenCode's TUI plugin describing the session family it shows, on stdin.
///
/// Keyed by the pane, like `state`, because the pane is the one thing that
/// stays put: a TUI can switch sessions at will, and the summary replaces
/// whatever the pane showed before. The plugin keeps it under the atomic
/// limit; an oversized line is dropped whole rather than torn.
fn summary(p: &Value, kind: &str, inbox: &Path, spool: &Path) {
    if !p.is_object() {
        return;
    }
    let (pid, (mux, mux_session, pane)) = match agent_pid() {
        Agent::Own(pid) => (pid, location()),
        Agent::Host(_) => return,
        Agent::Unknown => (0, location()),
    };
    if pane.is_empty() {
        return;
    }
    let line = json!({
        "kind": kind,
        "session": format!("pane:{mux}/{mux_session}/{pane}"),
        "mux": mux,
        "mux_session": mux_session,
        "pane": pane,
        "pid": pid,
        "starttime": starttime(pid),
        "report": p,
    });
    publish(spool, "inbox", inbox, line);
}

pub fn default_inbox(state_dir: &Path) -> PathBuf {
    state_dir.join("inbox.jsonl")
}

pub fn default_spool(state_dir: &Path) -> PathBuf {
    state_dir.join("hook-spool")
}

/// What one drain did.
#[derive(Default)]
pub struct Drained {
    /// Whether anything reached either journal.
    pub any: bool,
    /// The transcript of each session that registered: the ones about to be
    /// written to, for whoever watches transcripts to look at first.
    pub transcripts: Vec<PathBuf>,
}

/// Moves ready spool records into the observer-owned journals, once each.
///
/// A record is appended and then its spool file removed, and a crash between
/// the two leaves a file whose record is already in a journal. Telling those
/// apart used to mean reading both journals through for the ids in them, on
/// every drain: megabytes read for each hook that fired, to rule out something
/// that can only have happened before this process started.
///
/// So the journals are read for that once. A drain that read every file in
/// the spool and appended what it meant to leaves only files it knows about:
/// those it could not remove, which it remembers, and those that arrive
/// later, which are new. The journals are read again after a drain that fell
/// short of that: what a failed append left behind is not known, and nor is
/// what a file that could not be read holds.
#[derive(Default)]
pub struct Drain {
    /// Whether every record in a journal whose spool file may still exist is
    /// in `unacknowledged`.
    primed: bool,
    /// Records appended whose spool files would not go away.
    unacknowledged: BTreeSet<String>,
}

impl Drain {
    pub fn run(&mut self, spool: &Path, register: &Path, inbox: &Path) -> Drained {
        let mut ready: Vec<PathBuf> = std::fs::read_dir(spool)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "ready"))
                    .collect()
            })
            .unwrap_or_default();
        ready.sort();
        if ready.is_empty() {
            return Drained::default();
        }
        // What was remembered is used up either way: this drain meets every
        // file there is, and remembers afresh the ones it cannot remove.
        let mut seen = std::mem::take(&mut self.unacknowledged);
        if !self.primed {
            seen = spool_ids(register);
            seen.extend(spool_ids(inbox));
        }
        let mut register_lines = Vec::new();
        let mut inbox_lines = Vec::new();
        let mut register_files = Vec::new();
        let mut inbox_files = Vec::new();
        let mut duplicate_files = Vec::new();
        let mut transcripts = Vec::new();
        let mut read_them_all = true;
        for path in ready {
            // A file that cannot be read may hold a record already appended.
            let Ok(bytes) = std::fs::read(&path) else {
                read_them_all = false;
                continue;
            };
            // A file that is not a record was never appended as one.
            let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let Some(id) = record.get("id").and_then(Value::as_str) else {
                continue;
            };
            if seen.contains(id) {
                duplicate_files.push((path, id.to_string()));
                continue;
            }
            let channel = record.get("channel").and_then(Value::as_str).unwrap_or("");
            let Some(mut payload) = record.get("payload").cloned() else {
                continue;
            };
            let Some(object) = payload.as_object_mut() else {
                continue;
            };
            object.insert("_spool_id".into(), json!(id));
            object.insert(
                "_spooled_at".into(),
                record.get("queued_at").cloned().unwrap_or(json!(0)),
            );
            match channel {
                "register" => {
                    let transcript = s(&payload, "transcript");
                    if !transcript.is_empty() {
                        transcripts.push(PathBuf::from(transcript));
                    }
                    register_lines.push(payload.to_string());
                    register_files.push((path, id.to_string()));
                }
                "inbox" => {
                    inbox_lines.push(payload.to_string());
                    inbox_files.push((path, id.to_string()));
                }
                _ => {}
            }
            seen.insert(id.to_string());
        }
        let register_ok = append_lines(register, &register_lines);
        let inbox_ok = append_lines(inbox, &inbox_lines);
        if register_ok {
            acknowledge(&register_files, &mut self.unacknowledged);
        }
        if inbox_ok {
            acknowledge(&inbox_files, &mut self.unacknowledged);
        }
        acknowledge(&duplicate_files, &mut self.unacknowledged);
        self.primed = register_ok && inbox_ok && read_them_all;
        Drained {
            any: (register_ok && !register_lines.is_empty())
                || (inbox_ok && !inbox_lines.is_empty()),
            transcripts,
        }
    }
}

/// One drain by an observer that remembers nothing, as one just started is.
#[cfg(test)]
fn drain_to_journals(spool: &Path, register: &Path, inbox: &Path) -> bool {
    Drain::default().run(spool, register, inbox).any
}

fn append_lines(path: &Path, lines: &[String]) -> bool {
    if lines.is_empty() {
        return true;
    }
    if let Some(dir) = path.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return false;
    };
    let mut text = lines.join("\n");
    text.push('\n');
    file.write_all(text.as_bytes()).is_ok() && file.sync_data().is_ok()
}

/// Remove the spool files of records that are now in a journal, and note the
/// id of any that will not go: it is in a journal, and will be met again.
fn acknowledge(files: &[(PathBuf, String)], unacknowledged: &mut BTreeSet<String>) {
    for (path, id) in files {
        if std::fs::remove_file(path).is_err() && path.exists() {
            unacknowledged.insert(id.clone());
        }
    }
}

fn spool_ids(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .into_iter()
        .flat_map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter_map(|value| {
                    value
                        .get("_spool_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// What is known of the inbox without reading it: enough to tell whether
/// compacting it is due.
///
/// That is asked after every drain, and nearly always the answer is no. Asked
/// of the file, it cost reading and parsing all of it each time.
#[derive(Default)]
pub struct Inbox {
    follower: Follower,
    /// How many records it holds.
    held: usize,
    /// The earliest time any of them was queued at.
    oldest: Option<u64>,
}

impl Inbox {
    /// [`compact_inbox`], once what is already known of the file says it is
    /// due. The file is the observer's to replace, so having replaced it
    /// this starts over on whatever is there now.
    pub fn compact(&mut self, path: &Path, now: u64) -> bool {
        let polled = self.follower.poll(path);
        if polled.fresh {
            self.held = 0;
            self.oldest = None;
        }
        for line in &polled.lines {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            self.held += 1;
            if let Some(queued) = value.get("_spooled_at").and_then(Value::as_u64) {
                self.oldest = Some(self.oldest.map_or(queued, |oldest| oldest.min(queued)));
            }
        }
        let stale = self.oldest.is_some_and(|oldest| oldest < overdue(now));
        if !stale && !crowded(self.held, self.follower.offset() as usize) {
            return false;
        }
        let compacted = compact_inbox(path, now);
        *self = Self::default();
        compacted
    }
}

/// Records queued before this are past the age limit by more than the slack.
fn overdue(now: u64) -> u64 {
    now.saturating_sub(JOURNAL_MAX_AGE_SECS + JOURNAL_MAX_AGE_SECS / DRIFT as u64)
}

/// Whether an inbox of this many records and bytes is past a bound by more
/// than the slack.
fn crowded(records: usize, bytes: usize) -> bool {
    records > JOURNAL_MAX_RECORDS + JOURNAL_MAX_RECORDS / DRIFT
        || bytes > JOURNAL_MAX_BYTES + JOURNAL_MAX_BYTES / DRIFT
}

/// Compact the observer-owned inbox after its current cursor has consumed it.
///
/// Only once a bound has been overshot by an eighth, and then back to the
/// bound itself. This runs after every drain, and an inbox holding its limit
/// of records has one too many after every drain: trimmed exactly, the whole
/// file was rewritten for each hook that fired, to drop one line from the
/// front. The same goes for age, where under steady traffic some record is
/// always just past seven days.
pub fn compact_inbox(path: &Path, now: u64) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let cutoff = now.saturating_sub(JOURNAL_MAX_AGE_SECS);
    let overdue = overdue(now);
    let mut stale = false;
    let mut held = 0;
    let mut lines: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let value = serde_json::from_str::<Value>(line).ok()?;
            held += 1;
            let queued = value.get("_spooled_at").and_then(Value::as_u64);
            stale |= queued.is_some_and(|timestamp| timestamp < overdue);
            if queued.is_some_and(|timestamp| timestamp < cutoff) {
                return None;
            }
            Some(value.to_string())
        })
        .collect();
    if !stale && !crowded(held, text.len()) {
        return false;
    }
    if lines.len() > JOURNAL_MAX_RECORDS {
        lines.drain(..lines.len() - JOURNAL_MAX_RECORDS);
    }
    while lines.len() > 1
        && lines.iter().map(|line| line.len() + 1).sum::<usize>() > JOURNAL_MAX_BYTES
    {
        lines.remove(0);
    }
    let mut compacted = lines.join("\n");
    if !compacted.is_empty() {
        compacted.push('\n');
    }
    if compacted == text {
        return false;
    }
    write_atomic(path, &compacted)
}

/// Bound abandoned ready/temporary spool files after attempting a normal drain.
/// Only regular files in the agentbus naming namespace are candidates.
pub fn prune_spool(spool: &Path, now: u64) -> usize {
    let cutoff = now.saturating_sub(JOURNAL_MAX_AGE_SECS);
    let mut files: Vec<(PathBuf, u64, u64)> = std::fs::read_dir(spool)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    let path = entry.path();
                    let extension = path.extension().and_then(|value| value.to_str());
                    if !matches!(extension, Some("ready" | "tmp")) {
                        return None;
                    }
                    let file_type = entry.file_type().ok()?;
                    if !file_type.is_file() || file_type.is_symlink() {
                        return None;
                    }
                    let metadata = entry.metadata().ok()?;
                    let modified = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|duration| duration.as_secs())
                        .unwrap_or(0);
                    Some((path, metadata.len(), modified))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by_key(|(_, _, modified)| *modified);
    let mut removed = 0;
    for (path, _, modified) in &files {
        if *modified < cutoff && std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    files.retain(|(path, _, _)| path.exists());
    let mut total = files.iter().map(|(_, bytes, _)| *bytes).sum::<u64>();
    for (path, bytes, _) in files {
        if total <= JOURNAL_MAX_BYTES as u64 {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(bytes);
            removed += 1;
        }
    }
    removed
}

fn write_atomic(path: &Path, text: &str) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, text).is_ok() && std::fs::rename(tmp, path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("agentbus-hook-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (
            dir.join("spool"),
            dir.join("register.jsonl"),
            dir.join("inbox.jsonl"),
        )
    }

    fn ancestry(lines: &[&str]) -> Vec<(u32, String)> {
        lines
            .iter()
            .enumerate()
            .map(|(i, c)| (100 + i as u32, c.to_string()))
            .collect()
    }

    #[test]
    fn a_hook_under_codex_itself_registers_that_process() {
        let chain = ancestry(&[
            "/bin/sh -c /home/u/.local/bin/agentbus hook register",
            "/home/u/.codex/bin/codex --sandbox read-only",
            "vessel server",
        ]);
        assert_eq!(classify(&chain), Agent::Own(101));
        assert_eq!(classify(&ancestry(&["claude --resume"])), Agent::Own(100));
        assert_eq!(classify(&ancestry(&["bash", "init"])), Agent::Unknown);
    }

    /// bn-3c9. A hook run by codex's shared app-server registers it as the
    /// host, and never the TUI that happened to start it.
    #[test]
    fn a_hook_under_the_shared_app_server_registers_it_as_host() {
        let daemon = "/home/u/.codex/packages/standalone/releases/0.159.2/bin/codex \
                      app-server --listen unix:// --managed-daemon";
        assert_eq!(
            classify(&ancestry(&[
                "/bin/sh -c agentbus hook register",
                daemon,
                "systemd --user"
            ])),
            Agent::Host(101)
        );
        assert_eq!(
            classify(&ancestry(&[daemon, "codex --model x", "vessel server"])),
            Agent::Host(100)
        );
        // Named `app-server` only as part of a longer word, or not by codex.
        assert_eq!(
            classify(&ancestry(&["codex --profile my-app-server"])),
            Agent::Own(100)
        );
    }

    #[test]
    fn pi_is_matched_by_name_not_substring() {
        assert_eq!(
            classify(&ancestry(&["pi                ", "zellij --server"])),
            Agent::Own(100)
        );
        assert_eq!(
            classify(&ancestry(&[
                "/usr/bin/pipewire",
                "node /home/u/.bun/bin/pi -c"
            ])),
            Agent::Own(101)
        );
        assert_eq!(
            classify(&ancestry(&["curl https://api.example", "spinner --pi"])),
            Agent::Unknown
        );
    }

    #[test]
    fn concurrent_hook_records_do_not_overwrite_each_other() {
        let (spool, register, inbox) = fixture("concurrent");
        let mut workers = Vec::new();
        for n in 0..16 {
            let spool = spool.clone();
            workers.push(std::thread::spawn(move || {
                assert!(enqueue(
                    &spool,
                    "inbox",
                    json!({"kind":"state", "session":format!("s-{n}")})
                ));
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 16);
        assert!(drain_to_journals(&spool, &register, &inbox));
        assert_eq!(std::fs::read_to_string(inbox).unwrap().lines().count(), 16);
        assert_eq!(std::fs::read_dir(spool).unwrap().count(), 0);
    }

    #[test]
    fn replayed_spool_record_is_deduplicated_after_append_before_ack() {
        let (spool, register, inbox) = fixture("dedup");
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"s"})
        ));
        let original = std::fs::read_dir(&spool)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let record = std::fs::read_to_string(&original).unwrap();
        assert!(drain_to_journals(&spool, &register, &inbox));
        std::fs::write(spool.join("replayed.ready"), record).unwrap();
        assert!(!drain_to_journals(&spool, &register, &inbox));
        assert_eq!(std::fs::read_to_string(inbox).unwrap().lines().count(), 1);
        assert_eq!(std::fs::read_dir(spool).unwrap().count(), 0);
    }

    fn only_spool_file(spool: &Path) -> PathBuf {
        let mut files = std::fs::read_dir(spool).unwrap();
        let path = files.next().unwrap().unwrap().path();
        assert!(files.next().is_none());
        path
    }

    fn lines(path: &Path) -> usize {
        std::fs::read_to_string(path).unwrap().lines().count()
    }

    /// The crash window without the crash: the record is in the journal and
    /// its spool file is still there, because it would not be removed.
    #[test]
    fn a_record_whose_spool_file_will_not_go_is_appended_once() {
        use std::os::unix::fs::PermissionsExt;
        let (spool, register, inbox) = fixture("unacknowledged");
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"s"})
        ));
        let mode = |mode| std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(mode));
        // Readable, but nothing in it can be unlinked.
        mode(0o500).unwrap();
        let mut drain = Drain::default();
        assert!(drain.run(&spool, &register, &inbox).any);
        if std::fs::read_dir(&spool).unwrap().count() == 0 {
            // Running as root, which no permission stops.
            mode(0o700).unwrap();
            return;
        }
        // Met again, drain after drain, and not appended again.
        for _ in 0..3 {
            assert!(!drain.run(&spool, &register, &inbox).any);
            assert_eq!(lines(&inbox), 1);
        }
        mode(0o700).unwrap();
        assert!(!drain.run(&spool, &register, &inbox).any);
        assert_eq!(lines(&inbox), 1);
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);
        // And it is not held against a later record.
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"t"})
        ));
        assert!(drain.run(&spool, &register, &inbox).any);
        assert_eq!(lines(&inbox), 2);
    }

    /// What a failed append left in the journal is not known, so the next
    /// drain finds out from the journal rather than from memory.
    #[test]
    fn a_failed_append_is_settled_by_reading_the_journals_again() {
        let (spool, register, inbox) = fixture("failed-append");
        let mut drain = Drain::default();
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"a"})
        ));
        assert!(drain.run(&spool, &register, &inbox).any);

        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"b"})
        ));
        let record: Value =
            serde_json::from_str(&std::fs::read_to_string(only_spool_file(&spool)).unwrap())
                .unwrap();
        let id = record["id"].as_str().unwrap();
        // The inbox cannot be appended to: it is a directory.
        let aside = inbox.with_extension("aside");
        std::fs::rename(&inbox, &aside).unwrap();
        std::fs::create_dir(&inbox).unwrap();
        assert!(!drain.run(&spool, &register, &inbox).any);
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 1);

        // Back, and with the record in it after all, as when the write
        // landed and only the report of it failed.
        std::fs::remove_dir(&inbox).unwrap();
        std::fs::rename(&aside, &inbox).unwrap();
        let landed = json!({"kind":"state", "session":"b", "_spool_id": id}).to_string() + "\n";
        std::fs::write(&inbox, std::fs::read_to_string(&inbox).unwrap() + &landed).unwrap();
        assert!(!drain.run(&spool, &register, &inbox).any);
        assert_eq!(lines(&inbox), 2);
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);
    }

    /// A spool file that cannot be read may hold a record that is already in
    /// a journal, so a drain that met one does not vouch for the journals.
    #[test]
    fn a_spool_file_that_could_not_be_read_sends_the_next_drain_to_the_journals() {
        use std::os::unix::fs::PermissionsExt;
        let (spool, register, inbox) = fixture("unreadable");
        let mut drain = Drain::default();
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"a"})
        ));
        assert!(drain.run(&spool, &register, &inbox).any);

        // In the inbox already, and in the spool where it cannot be read.
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"b"})
        ));
        let file = only_spool_file(&spool);
        let record: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let landed = json!({"kind":"state", "session":"b", "_spool_id": record["id"]});
        std::fs::write(
            &inbox,
            std::fs::read_to_string(&inbox).unwrap() + &landed.to_string() + "\n",
        )
        .unwrap();
        let mode = |mode| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode));
        mode(0o000).unwrap();
        if std::fs::read(&file).is_ok() {
            // Running as root, which no permission stops.
            return;
        }
        assert!(!drain.run(&spool, &register, &inbox).any);
        assert_eq!(lines(&inbox), 2);

        mode(0o600).unwrap();
        assert!(!drain.run(&spool, &register, &inbox).any);
        assert_eq!(lines(&inbox), 2);
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);
    }

    /// The saving itself, pinned from the outside: after a clean drain the
    /// journals are not read for ids, so one planted there since is not seen.
    /// Nothing but a drain writes spool ids into them, which is why that is
    /// safe, and a drain that has just started does read them.
    #[test]
    fn only_a_drain_that_cannot_vouch_for_the_journals_reads_them() {
        let (spool, register, inbox) = fixture("primed");
        let mut drain = Drain::default();
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"a"})
        ));
        assert!(drain.run(&spool, &register, &inbox).any);

        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"state", "session":"b"})
        ));
        let text = std::fs::read_to_string(only_spool_file(&spool)).unwrap();
        let record: Value = serde_json::from_str(&text).unwrap();
        let planted = json!({"kind":"state", "session":"b", "_spool_id": record["id"]});
        std::fs::write(
            &inbox,
            std::fs::read_to_string(&inbox).unwrap() + &planted.to_string() + "\n",
        )
        .unwrap();
        assert!(drain.run(&spool, &register, &inbox).any);
        assert_eq!(lines(&inbox), 3);

        // The same record again, to a drain with nothing to go on.
        std::fs::write(spool.join("again.ready"), text).unwrap();
        assert!(!Drain::default().run(&spool, &register, &inbox).any);
        assert_eq!(lines(&inbox), 3);
    }

    #[test]
    fn a_drain_says_which_transcripts_were_registered() {
        let (spool, register, inbox) = fixture("transcripts");
        let registration = |session: &str, transcript: &str| json!({"session_id": session, "transcript": transcript, "pane": "1"});
        assert!(enqueue(&spool, "register", registration("a", "/t/a.jsonl")));
        // One that names none, and a report, which is not a registration.
        assert!(enqueue(&spool, "register", registration("b", "")));
        assert!(enqueue(
            &spool,
            "inbox",
            json!({"kind":"turn_end", "session":"c", "transcript":"/t/c.jsonl"})
        ));
        let mut drain = Drain::default();
        let drained = drain.run(&spool, &register, &inbox);
        assert!(drained.any);
        assert_eq!(drained.transcripts, [PathBuf::from("/t/a.jsonl")]);
        assert_eq!((lines(&register), lines(&inbox)), (2, 1));
        // Nothing waiting, nothing said.
        let idle = drain.run(&spool, &register, &inbox);
        assert!(!idle.any && idle.transcripts.is_empty());
    }

    /// Deciding from what was kept up with must come out as deciding from
    /// the whole file does, every time, or one of them is wrong.
    #[test]
    fn compacting_from_what_is_known_matches_compacting_from_the_file() {
        let (_, known, whole) = fixture("compact-known");
        let append = |text: &str| {
            for path in [&known, &whole] {
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .unwrap();
                file.write_all(text.as_bytes()).unwrap();
            }
        };
        let mut inbox = Inbox::default();
        let mut compactions = Vec::new();
        let mut check = |step: &str, now: u64| {
            let did = inbox.compact(&known, now);
            assert_eq!(did, compact_inbox(&whole, now), "{step}");
            assert_eq!(
                std::fs::read_to_string(&known).ok(),
                std::fs::read_to_string(&whole).ok(),
                "{step}"
            );
            if did {
                compactions.push(step.to_string());
            }
        };

        // Nothing there at all, then nearly as much as is allowed.
        let start = 1_000_000;
        check("empty", start);
        let allowed = JOURNAL_MAX_RECORDS + JOURNAL_MAX_RECORDS / DRIFT;
        let bulk: String = (0..allowed - 3)
            .map(|n| queued(&format!("s{n}"), start + n as u64))
            .collect();
        append(&bulk);
        check("nearly full", start);
        // Lines that are no record do not count towards it, in either.
        append("not json\n");
        append("{\"kind\":\"state\",\"session\":\"undated\"}\n");
        check("undated", start);
        for n in 0..6 {
            append(&queued(&format!("more{n}"), start + 20_000));
            check(&format!("more{n}"), start + 20_000);
        }
        // Then time alone. That trim took the file from one past what is
        // allowed back to the limit, so the oldest record left is the one
        // after those; it passes the age limit and its slack.
        let oldest = start + (allowed + 1 - JOURNAL_MAX_RECORDS) as u64;
        let limit = oldest + JOURNAL_MAX_AGE_SECS + SLACK;
        append(&queued("later", limit));
        check("at the limit", limit);
        check("past the limit", limit + 1);
        append(&queued("last", limit + 2));
        check("after", limit + 2);

        drop(check);
        assert_eq!(compactions, ["more2", "past the limit"]);
    }

    /// What is counted is what is in the file now. An inbox that is not the
    /// one counted before is counted from its first line.
    #[test]
    fn the_inbox_tally_starts_over_with_a_file_that_is_not_the_one_it_counted() {
        let (_, _, path) = fixture("tally-fresh");
        let mut inbox = Inbox::default();
        std::fs::write(&path, queued("a", 50) + &queued("b", 40) + "not json\n").unwrap();
        assert!(!inbox.compact(&path, 100));
        assert_eq!((inbox.held, inbox.oldest), (2, Some(40)));
        // Appended to: counted on from where it was.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(queued("c", 60).as_bytes()).unwrap();
        assert!(!inbox.compact(&path, 100));
        assert_eq!((inbox.held, inbox.oldest), (3, Some(40)));

        // Replaced. The old file is held open, so that its inode cannot be
        // handed straight to the replacement.
        let _held = std::fs::File::open(&path).unwrap();
        let tmp = path.with_extension("jsonl.tmp");
        std::fs::write(&tmp, queued("z", 70)).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        assert!(!inbox.compact(&path, 100));
        assert_eq!((inbox.held, inbox.oldest), (1, Some(70)));

        std::fs::remove_file(&path).unwrap();
        assert!(!inbox.compact(&path, 100));
        assert_eq!((inbox.held, inbox.oldest), (0, None));
    }

    /// A record queued at `at`, as `drain_to_journals` writes one.
    fn queued(session: &str, at: u64) -> String {
        json!({"kind": "state", "session": session, "_spooled_at": at}).to_string() + "\n"
    }

    const SLACK: u64 = JOURNAL_MAX_AGE_SECS / DRIFT as u64;

    #[test]
    fn inbox_compaction_expires_timestamped_history() {
        let (_, _, inbox) = fixture("compact");
        // `old` is past the age limit by more than the slack; `aged` is past
        // it too, but not by enough to have caused a rewrite on its own.
        let now = 10 + JOURNAL_MAX_AGE_SECS + SLACK + 1;
        let text = queued("old", 10) + &queued("aged", 5 + SLACK) + &queued("new", now);
        std::fs::write(&inbox, text).unwrap();
        assert!(compact_inbox(&inbox, now));
        let text = std::fs::read_to_string(inbox).unwrap();
        assert!(!text.contains("old"));
        // Once it does rewrite, everything past the limit goes.
        assert!(!text.contains("aged"));
        assert!(text.contains("new"));
    }

    #[test]
    fn a_record_just_past_the_age_limit_is_not_worth_a_rewrite() {
        let (_, _, inbox) = fixture("compact-slack");
        // The last moment `aged` is left alone, then the first it is not.
        let last = 10 + JOURNAL_MAX_AGE_SECS + SLACK;
        let text = queued("aged", 10) + &queued("new", last);
        std::fs::write(&inbox, &text).unwrap();
        let before = crate::journal::Stamp::of(&inbox);
        assert!(!compact_inbox(&inbox, last));
        assert_eq!(crate::journal::Stamp::of(&inbox), before);
        assert!(compact_inbox(&inbox, last + 1));
        assert_eq!(std::fs::read_to_string(inbox).unwrap(), queued("new", last));
    }

    /// The case that used to rewrite the whole inbox for every hook: full,
    /// and one record arrives.
    #[test]
    fn a_full_inbox_is_trimmed_once_per_eighth_not_once_per_record() {
        let (_, _, inbox) = fixture("compact-full");
        let mut text: String = (0..JOURNAL_MAX_RECORDS)
            .map(|n| queued(&format!("s{n}"), 100))
            .collect();
        let allowed = JOURNAL_MAX_RECORDS + JOURNAL_MAX_RECORDS / DRIFT;
        for n in JOURNAL_MAX_RECORDS..allowed {
            text += &queued(&format!("s{n}"), 100);
        }
        std::fs::write(&inbox, &text).unwrap();
        assert!(!compact_inbox(&inbox, 100));

        text += &queued("last", 100);
        std::fs::write(&inbox, &text).unwrap();
        assert!(compact_inbox(&inbox, 100));
        let kept = std::fs::read_to_string(&inbox).unwrap();
        assert_eq!(kept.lines().count(), JOURNAL_MAX_RECORDS);
        // Oldest first out, newest kept.
        assert!(!kept.contains("\"s0\""));
        assert!(kept.contains("\"last\""));
    }
}
