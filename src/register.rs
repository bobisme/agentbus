//! Session -> pane registrations, and whether they are still true.
//!
//! Transcripts say everything about a session except where it is. This is the
//! one fact that has to be reported rather than observed, so it is kept
//! deliberately small: an identity bridge, not a second data source.

use crate::journal::{Follower, DRIFT};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// Rewrite append history as one newest record per session. Hooks publish into
/// a separate spool, so this observer-owned replace cannot race a hook writer.
///
/// Only once it is worth it. A session registers again on every prompt, so
/// "one record per session" held exactly meant rewriting every registration
/// each time anyone typed. Superseded lines cost a reader nothing — `load`
/// takes the newest — so they are left until they amount to an eighth of the
/// file, and the same slack applies to the cap on sessions.
pub fn compact(path: &Path, max_sessions: usize) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let written = text.lines().filter(|line| !line.is_empty()).count();
    let mut latest: BTreeMap<String, (usize, Value)> = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(session) = value.get("session_id").and_then(Value::as_str) else {
            continue;
        };
        if session.is_empty() {
            continue;
        }
        latest.insert(session.to_string(), (index, value));
    }
    let mut records: Vec<(usize, Value)> = latest.into_values().collect();
    records.sort_by_key(|(index, _)| *index);
    if records.len() > max_sessions {
        records.drain(..records.len() - max_sessions);
    }
    if !overgrown(written, records.len()) {
        return false;
    }
    let mut compacted = records
        .into_iter()
        .map(|(_, value)| value.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    if !compacted.is_empty() {
        compacted.push('\n');
    }
    if compacted == text {
        return false;
    }
    let Some(dir) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, compacted).is_ok() && std::fs::rename(tmp, path).is_ok()
}

#[derive(Clone, Debug, Default)]
pub struct Pane {
    /// Which multiplexer, so a subscriber can ignore locations it cannot render.
    pub mux: String,
    pub mux_session: String,
    pub pane: String,
    /// The session's own transcript. Claude keeps each subagent's sidecar in a
    /// directory derived from this path, which is the only place a hook-reported
    /// subagent's name can be found.
    pub transcript: String,
    pub pid: u64,
    /// Process start time, which makes the pid unambiguous across reuse.
    pub starttime: u64,
    /// A process serving many sessions, set instead of `pid` when the hook ran
    /// under one (codex's shared app-server). Nonzero `pid` and `host_pid`
    /// never coexist.
    pub host_pid: u64,
    pub host_starttime: u64,
    /// When the hook registered this session, in clock ticks since boot, the
    /// unit of a process start time. Only recorded for a hosted session.
    pub registered_tick: u64,
}

/// The registrations, kept up with rather than read again.
///
/// The observer wants them on every pass, a few times a second, and the file
/// changes when someone starts a session or sends a prompt: by one line,
/// appended. Read in full for that line, it was most of a megabyte parsed to
/// learn one session's pane, and parsed again to decide the file was not yet
/// worth compacting.
#[derive(Default)]
pub struct Cached {
    follower: Follower,
    panes: BTreeMap<String, Pane>,
    /// How many lines the file holds, superseded ones included.
    written: usize,
}

impl Cached {
    pub fn load(&mut self, path: &Path) -> &BTreeMap<String, Pane> {
        let polled = self.follower.poll(path);
        if polled.fresh {
            self.panes.clear();
            self.written = 0;
        }
        for line in &polled.lines {
            self.written += 1;
            if let Some((session, pane)) = registration(line) {
                self.panes.insert(session, pane);
            }
        }
        &self.panes
    }

    /// The registrations as of the last `load`, without looking for more.
    pub fn held(&self) -> &BTreeMap<String, Pane> {
        &self.panes
    }

    /// [`compact`], once what is already known of the file says it is due.
    ///
    /// The file is the observer's to replace, so having replaced it this
    /// starts over on whatever is there now.
    pub fn compact(&mut self, path: &Path, max_sessions: usize) -> bool {
        self.load(path);
        let kept = self.panes.len().min(max_sessions);
        if !overgrown(self.written, kept) {
            return false;
        }
        let compacted = compact(path, max_sessions);
        self.follower = Follower::default();
        compacted
    }
}

/// Whether a file of `written` lines, of which `kept` would survive, has
/// enough in it that would not to be worth rewriting.
fn overgrown(written: usize, kept: usize) -> bool {
    written.saturating_sub(kept).saturating_mul(DRIFT) > kept
}

/// Read every registration, newest wins. Re-read in full rather than tailed:
/// these are idempotent facts, so replaying them is free and the file can be
/// truncated by the hook without losing anything that still matters.
pub fn load(path: &Path) -> BTreeMap<String, Pane> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(registration)
        .collect()
}

/// One line of the register: the session it is about, and where that is.
fn registration(line: &str) -> Option<(String, Pane)> {
    let v = serde_json::from_str::<Value>(line).ok()?;
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let number = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    let session = s("session_id");
    if session.is_empty() {
        return None;
    }
    let pane = Pane {
        mux: s("mux"),
        mux_session: s("mux_session"),
        pane: s("pane"),
        transcript: s("transcript"),
        pid: number("pid"),
        starttime: number("starttime"),
        host_pid: number("host_pid"),
        host_starttime: number("host_starttime"),
        registered_tick: number("registered_tick"),
    };
    Some((session, pane))
}

/// A registration holds while the exact process that made it is still alive.
///
/// Identity is pid + start time, not pid alone: a recycled pid cannot have the
/// same start time, so this cannot end up pointing at an unrelated process. And
/// since a process does not move between panes, "same process still running" is
/// sufficient to keep believing where it lives.
///
/// This deliberately does not read /proc/<pid>/environ, which would confirm the
/// pane directly. That requires ptrace access, and under ptrace_scope=1 only a
/// descendant of the agent has it — so it works when run by hand from inside the
/// pane and fails as a background service, which is how this is actually run.
pub fn still_true(p: &Pane) -> bool {
    if p.pid == 0 {
        // No pid resolved, so liveness cannot be checked. Keep it: a mapping
        // that might be stale beats no mapping, and the subscriber drops rows
        // for panes it cannot see anyway.
        return true;
    }
    let Ok(txt) = std::fs::read_to_string(format!("/proc/{}/stat", p.pid)) else {
        return false;
    };
    if p.starttime == 0 {
        // Registered before start time was recorded; liveness alone is all we
        // can check for it.
        return true;
    }
    txt.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19))
        .and_then(|v| v.parse::<u64>().ok())
        .map(|t| t == p.starttime)
        .unwrap_or(false)
}

/// Whether this registration proves that the exact process exists right now.
///
/// Unlike `still_true`, this is intentionally strict: legacy registrations
/// without a pid or start time remain useful as pane hints, but cannot support
/// a system-wide claim that an agent is running. Zombies are no longer agents
/// either, even though their `/proc` entry has not yet been reaped.
pub fn exactly_live(p: &Pane) -> bool {
    process_is(p.pid, p.starttime)
}

/// `exactly_live` for the host a session was registered under. A live host
/// says the session can still be served, not that anyone is attached to it.
pub fn host_live(p: &Pane) -> bool {
    process_is(p.host_pid, p.host_starttime)
}

fn process_is(pid: u64, starttime: u64) -> bool {
    if pid == 0 || starttime == 0 {
        return false;
    }
    let Ok(txt) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    parse_stat(&txt)
        .map(|(state, started)| state != 'Z' && started == starttime)
        .unwrap_or(false)
}

/// `/proc/<pid>/stat` has a parenthesized command that may itself contain
/// spaces and parentheses, so fixed fields can only be counted after the last
/// `)`. Returns process state (field 3) and start time (field 22).
pub(crate) fn parse_stat(txt: &str) -> Option<(char, u64)> {
    let rest = txt.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let starttime = fields.nth(18)?.parse().ok()?;
    Some((state, starttime))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(state: char, starttime: u64) -> String {
        let between = std::iter::repeat_n("0", 18).collect::<Vec<_>>().join(" ");
        format!("123 (a command ) with spaces) {state} {between} {starttime} 0")
    }

    #[test]
    fn parses_state_and_starttime_after_a_strange_command() {
        assert_eq!(parse_stat(&stat('S', 987)), Some(('S', 987)));
    }

    #[test]
    fn zero_identity_is_never_exactly_live() {
        assert!(!exactly_live(&Pane::default()));
    }

    #[test]
    fn current_process_is_exactly_live() {
        let pid = std::process::id() as u64;
        let txt = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let (_, starttime) = parse_stat(&txt).unwrap();
        assert!(exactly_live(&Pane {
            pid,
            starttime,
            ..Default::default()
        }));
    }

    #[test]
    fn compaction_keeps_the_newest_bounded_registration_per_session() {
        let dir = std::env::temp_dir().join(format!("agentbus-register-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("register.jsonl");
        std::fs::write(
            &path,
            "{\"session_id\":\"a\",\"pane\":\"old\"}\n{\"session_id\":\"b\",\"pane\":\"b\"}\n{\"session_id\":\"a\",\"pane\":\"new\"}\n",
        )
        .unwrap();
        assert!(compact(&path, 2));
        let loaded = load(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["a"].pane, "new");
    }

    fn registration_line(session: &str, pane: &str) -> String {
        format!("{{\"session_id\":\"{session}\",\"pane\":\"{pane}\"}}\n")
    }

    /// A session registers again on every prompt. That must not rewrite
    /// every registration every time.
    #[test]
    fn superseded_registrations_are_left_until_they_are_an_eighth_of_the_file() {
        let dir =
            std::env::temp_dir().join(format!("agentbus-register-slack-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("register.jsonl");
        let mut text: String = (0..16)
            .map(|n| registration_line(&format!("s{n}"), "old"))
            .collect();
        text += &registration_line("s0", "new");
        text += &registration_line("s1", "new");
        std::fs::write(&path, &text).unwrap();
        // Two superseded lines beside sixteen sessions: exactly an eighth.
        assert!(!compact(&path, 10_000));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(load(&path)["s0"].pane, "new");

        text += &registration_line("s2", "new");
        std::fs::write(&path, &text).unwrap();
        assert!(compact(&path, 10_000));
        let compacted = std::fs::read_to_string(&path).unwrap();
        assert_eq!(compacted.lines().count(), 16);
        let loaded = load(&path);
        assert_eq!(
            (loaded["s2"].pane.as_str(), loaded["s3"].pane.as_str()),
            ("new", "old")
        );
    }

    /// Deciding from what was kept up with must come out as deciding from
    /// the whole file does, every time, or one of them is wrong.
    #[test]
    fn compacting_from_what_is_known_matches_compacting_from_the_file() {
        let dir =
            std::env::temp_dir().join(format!("agentbus-register-known-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (known, whole) = (dir.join("known.jsonl"), dir.join("whole.jsonl"));
        let append = |path: &Path, line: &str| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            std::io::Write::write_all(&mut file, line.as_bytes()).unwrap();
        };
        let mut cached = Cached::default();
        let mut compactions = 0;
        // Forty sessions, capped at thirty-two, registering again and again
        // in an order that repeats some far more than others.
        for step in 0..600usize {
            let session = format!("s{}", (step * step + step / 7) % 40);
            let line = match step % 50 {
                // Now and then, something that is no registration at all.
                49 => "not json\n".to_string(),
                _ => registration_line(&session, &format!("p{step}")),
            };
            append(&known, &line);
            append(&whole, &line);
            let did = cached.compact(&known, 32);
            assert_eq!(did, compact(&whole, 32), "at step {step}");
            compactions += usize::from(did);
            assert_eq!(
                std::fs::read_to_string(&known).unwrap(),
                std::fs::read_to_string(&whole).unwrap(),
                "at step {step}"
            );
            let loaded = load(&whole);
            assert_eq!(cached.load(&known).len(), loaded.len(), "at step {step}");
            for (session, pane) in cached.load(&known) {
                assert_eq!(pane.pane, loaded[session].pane, "at step {step}");
            }
        }
        // Often enough to have been exercised, and nothing like every time.
        assert!((5..200).contains(&compactions), "{compactions} compactions");
    }

    #[test]
    fn a_cached_load_follows_the_file() {
        let dir =
            std::env::temp_dir().join(format!("agentbus-register-cached-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("register.jsonl");
        let mut cached = Cached::default();
        assert!(cached.load(&path).is_empty());

        std::fs::write(&path, registration_line("a", "one")).unwrap();
        assert_eq!(cached.load(&path)["a"].pane, "one");
        // Appended to, as a drain does.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, registration_line("a", "two").as_bytes()).unwrap();
        assert_eq!(cached.load(&path)["a"].pane, "two");
        // Replaced, as a compaction does: a different file of the same name.
        let tmp = dir.join("register.jsonl.tmp");
        std::fs::write(&tmp, registration_line("b", "six")).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        assert_eq!(cached.load(&path).keys().collect::<Vec<_>>(), ["b"]);

        std::fs::remove_file(&path).unwrap();
        assert!(cached.load(&path).is_empty());
    }
}
