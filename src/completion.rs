//! Bounded completion history and generation watermarks for `agentbus wait`.
//!
//! This projection is deliberately separate from the verbose event log. It
//! carries a monotone generation so a waiter can take its watermark before
//! resolving a session without racing a fast turn.
//!
//! On disk it is a base and a journal (see `journal`). It was one file,
//! replaced whole for every turn that ended and read whole on every poll of
//! every waiter — fine at a few records, and at the ten thousand it is
//! allowed to hold, six megabytes written per turn and forty read per second
//! per waiter. Now a turn ending appends its one record (`Publisher`), and a
//! waiter reads what was appended since it last looked (`Reader`).
//!
//! What a reader sees is the base as last folded plus every record since,
//! so between folds it holds somewhat more history than the limits allow: the
//! publisher prunes its own copy on every push, but the files are pruned only
//! by a fold. That is the lazy side of the same contract, not a departure
//! from it. The base's `floor` and `pruned_epoch` describe exactly what that
//! base discarded, nothing after it has been discarded at all, and so a
//! lookup answers `Expired` precisely when the record it wanted is gone.

use crate::event::{self, Event, Kind};
use crate::journal::{self, Stamp, DRIFT};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Bumped only when a field is renamed, removed or changes meaning, the rule
/// `event::SNAPSHOT_VERSION` follows. `pruned_epoch` arrived under 1 without
/// one: it is additive, an older reader ignores it, and a file without it
/// still loads (see `legacy_pruned_epoch`).
const VERSION: u64 = 1;
const MAX_RESULT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_age_secs: u64,
    pub max_records: usize,
    pub max_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_age_secs: 7 * 24 * 60 * 60,
            max_records: 10_000,
            max_bytes: 64 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Index {
    pub generation: u64,
    /// Earliest generation that has not been discarded. A request below
    /// `floor - 1` has crossed retained history and must fail explicitly.
    pub floor: u64,
    /// Newest timestamp (epoch seconds, as `record_epoch` reads it) of any
    /// record ever discarded, or `None` if no record with a timestamp has
    /// been. Monotone, like `floor`, and its counterpart for `newest_since`:
    /// records are ordered by generation, not time, so a discarded record can
    /// be newer than every retained one and only this can say so.
    pub pruned_epoch: Option<u64>,
    records: Vec<Value>,
    limits: Limits,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    Found(Value),
    Pending,
    Expired { floor: u64 },
}

impl Default for Index {
    fn default() -> Self {
        Self {
            generation: 0,
            floor: 1,
            pruned_epoch: None,
            records: Vec::new(),
            limits: Limits::default(),
        }
    }
}

impl Index {
    #[cfg(test)]
    fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Everything published at `path`: the base, and the journal extending it.
    pub fn load(path: &Path) -> Self {
        View::read(path, journal::open(&journal::path_for(path))).index
    }

    /// The inverse of `encode`. Limits are not persisted, so these are always
    /// the defaults; a caller with others reapplies them.
    #[cfg(test)]
    fn decode(text: &str) -> Self {
        Self::decode_base(text).0
    }

    /// A base file, and the token of the journal that extends it. A base
    /// written before journals existed, or by a build without them, has none.
    fn decode_base(text: &str) -> (Self, Option<String>) {
        let Ok(mut value) = serde_json::from_str::<Value>(text) else {
            return (Self::default(), None);
        };
        if value.get("version").and_then(Value::as_u64) != Some(VERSION) {
            return (Self::default(), None);
        }
        let generation = value.get("generation").and_then(Value::as_u64).unwrap_or(0);
        let floor = value
            .get("floor")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);
        let records = match value.get_mut("records").map(Value::take) {
            Some(Value::Array(records)) => records,
            _ => Vec::new(),
        };
        let pruned_epoch = match value.get("pruned_epoch") {
            Some(field) => field.as_u64(),
            None => legacy_pruned_epoch(floor, &records),
        };
        let token = value
            .get("journal")
            .and_then(Value::as_str)
            .map(str::to_string);
        let index = Self {
            generation,
            floor,
            pruned_epoch,
            records,
            limits: Limits::default(),
        };
        (index, token)
    }

    /// Take one journal line: a record published after the base was written.
    ///
    /// Anything at or below the generation already held is passed over, so
    /// reading a line twice, or one the base had already folded in, is
    /// harmless. Nothing is pruned here: see the module's note on what a
    /// reader holds between folds.
    fn absorb(&mut self, line: &str) {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(generation) = record.get("generation").and_then(Value::as_u64) else {
            return;
        };
        if generation <= self.generation {
            return;
        }
        self.generation = generation;
        self.records.push(record);
    }

    pub fn push_events(&mut self, events: &[Event], now: u64) -> bool {
        let mut changed = false;
        for event in events {
            if !matches!(event.kind, Kind::TurnEnd { .. }) {
                continue;
            }
            self.generation = self.generation.saturating_add(1);
            let mut record = event.to_json();
            record
                .as_object_mut()
                .expect("event JSON is an object")
                .insert("generation".into(), json!(self.generation));
            if record_epoch(&record).is_none() {
                record
                    .as_object_mut()
                    .expect("event JSON is an object")
                    .insert("retained_at".into(), json!(now));
            }
            clamp_result(&mut record);
            self.records.push(record);
            changed = true;
        }
        if changed {
            self.prune(now);
        }
        changed
    }

    pub fn first_after(&self, session: &str, generation: u64) -> Lookup {
        if generation.saturating_add(1) < self.floor {
            return Lookup::Expired { floor: self.floor };
        }
        self.records
            .iter()
            .find(|record| {
                record.get("session").and_then(Value::as_str) == Some(session)
                    && record
                        .get("generation")
                        .and_then(Value::as_u64)
                        .is_some_and(|candidate| candidate > generation)
            })
            .cloned()
            .map(Lookup::Found)
            .unwrap_or(Lookup::Pending)
    }

    /// The newest completion for `session` that can have ended at or after
    /// `since_ms`, in epoch milliseconds.
    ///
    /// Milliseconds because a supervisor driving one session turn after turn
    /// marks `since` in the same second the previous turn ended (bn-m77), and
    /// at whole seconds that turn qualifies again and is returned as the next
    /// one. Both sources stamp turn ends to the millisecond, so the two are
    /// told apart as long as the caller's mark is as fine; a whole-second
    /// mark behaves as it always did.
    pub fn newest_since(&self, session: &str, since_ms: u64) -> Lookup {
        let found = self.records.iter().rev().find(|record| {
            record.get("session").and_then(Value::as_str) == Some(session)
                && record_latest_ms(record).is_some_and(|latest| latest >= since_ms)
        });
        if let Some(record) = found {
            return Lookup::Found(record.clone());
        }
        // Not "since is older than the oldest retained record": retention is
        // by generation, so the first retained record need not be the oldest
        // by time, and a discarded answer newer than `since` can sit behind it.
        //
        // `pruned_epoch` is whole seconds, so this refuses any `since` inside
        // the second of the newest discarded answer, even one after it. That
        // errs toward `Expired`, the answer that can be retried.
        if self
            .pruned_epoch
            .is_some_and(|pruned| since_ms / 1000 <= pruned)
        {
            Lookup::Expired { floor: self.floor }
        } else {
            Lookup::Pending
        }
    }

    fn document(&self, token: Option<&str>) -> String {
        let mut document = json!({
            "version": VERSION,
            "generation": self.generation,
            "floor": self.floor,
            "pruned_epoch": self.pruned_epoch,
            "records": self.records,
        });
        if let Some(token) = token {
            document["journal"] = json!(token);
        }
        serde_json::to_string(&document).unwrap_or_default()
    }

    pub fn encode(&self) -> String {
        self.document(None)
    }

    /// The whole index as one base file with no journal: what a build before
    /// journals published, and so what a reader must still follow.
    #[cfg(test)]
    pub fn write_atomic(&self, path: &Path) -> bool {
        journal::replace(path, &self.encode(), false)
    }

    fn prune(&mut self, now: u64) {
        let cutoff = now.saturating_sub(self.limits.max_age_secs);
        while self
            .records
            .first()
            .is_some_and(|record| record_epoch(record).is_some_and(|timestamp| timestamp < cutoff))
        {
            self.remove_oldest();
        }
        while self.records.len() > self.limits.max_records {
            self.remove_oldest();
        }
        while self.records.len() > 1 && self.encode().len() > self.limits.max_bytes {
            self.remove_oldest();
        }
    }

    fn remove_oldest(&mut self) {
        if self.records.is_empty() {
            return;
        }
        let removed = self.records.remove(0);
        if let Some(generation) = removed.get("generation").and_then(Value::as_u64) {
            self.floor = self.floor.max(generation.saturating_add(1));
        }
        // A record with no timestamp at all is left out, and that is exact
        // rather than lax: `newest_since` can never match such a record while
        // it is retained, so discarding it cannot hide an answer. It only
        // arises from a loaded file, since `push_events` stamps `retained_at`
        // on anything whose `ts` does not parse.
        if let Some(epoch) = record_epoch(&removed) {
            self.pruned_epoch = Some(self.pruned_epoch.map_or(epoch, |seen| seen.max(epoch)));
        }
    }
}

/// What one read of the two files found, and how to tell whether they have
/// changed since.
struct View {
    index: Index,
    base: Option<Stamp>,
    journal: Option<Stamp>,
    /// Just past the last journal line taken.
    offset: u64,
    /// Whether that journal extends that base. If not, the base stands alone
    /// and the journal has nothing to add until one of them is replaced.
    follows: bool,
}

impl View {
    /// Read both files from the start. The journal is handed in already
    /// open, so the caller's test of whether it has changed and this read of
    /// it concern the same file.
    ///
    /// The journal is read first, and the order is the whole of the safety
    /// argument. A fold replaces the base and then the journal; whichever
    /// journal this is, the base read after it is the one it extends or a
    /// later one, and a later one already holds everything this journal says
    /// (their tokens differ, and the journal is dropped). Read the other way
    /// round, a fold landing between the two reads would pair the old base
    /// with the new journal, and the view would have lost every record of the
    /// journal that fold consumed — a step backwards, from which `wait` would
    /// take a watermark too low and then report a turn that had already ended
    /// before it was asked as the one it was asked about.
    fn read(base: &Path, journal: Option<(std::fs::File, Stamp)>) -> Self {
        let (lines, offset, journal) = match journal {
            Some((mut file, stamp)) => {
                let (lines, offset) = journal::read_from(&mut file, 0);
                (lines, offset, Some(stamp))
            }
            None => (Vec::new(), 0, None),
        };
        let mut text = String::new();
        let stamp = std::fs::File::open(base).ok().and_then(|mut file| {
            let stamp = Stamp::of_file(&file)?;
            file.read_to_string(&mut text).ok()?;
            Some(stamp)
        });
        let (mut index, token) = match stamp {
            Some(_) => Index::decode_base(&text),
            None => (Index::default(), None),
        };
        let follows =
            token.is_some() && lines.first().and_then(|line| journal::extends(line)) == token;
        if follows {
            for line in &lines[1..] {
                index.absorb(line);
            }
        }
        Self {
            index,
            base: stamp,
            journal,
            offset,
            follows,
        }
    }
}

/// A reader's copy of the published index, kept current as cheaply as the
/// files allow.
///
/// `wait` asks every 150 ms, and what it used to do each time was read and
/// parse the entire index. Now it compares what the two files are with what
/// they were. Unchanged, and the only possible news is at the end of the
/// journal, so that is all that is read. Either one replaced — a fold, or a
/// publisher without journals rewriting the base — and both are read again.
pub struct Reader {
    base: PathBuf,
    journal: PathBuf,
    view: Option<View>,
}

impl Reader {
    pub fn new(path: &Path) -> Self {
        Self {
            base: path.to_path_buf(),
            journal: journal::path_for(path),
            view: None,
        }
    }

    /// The index as published now.
    pub fn refresh(&mut self) -> &Index {
        let journal = journal::open(&self.journal);
        let base = Stamp::of(&self.base);
        let unchanged = self.view.as_ref().is_some_and(|view| {
            let same_journal = match (&journal, &view.journal) {
                (Some((_, now)), Some(then)) => now.same_file(then),
                (None, None) => true,
                _ => false,
            };
            // Both, not the journal alone. A journal's identity is an inode
            // number, which the filesystem may hand to a later journal; the
            // base's stamp carries its size and time as well, and every fold
            // changes it.
            same_journal && base == view.base
        });
        match (&mut self.view, journal) {
            (Some(view), journal) if unchanged => {
                if let (true, Some((mut file, _))) = (view.follows, journal) {
                    let (lines, offset) = journal::read_from(&mut file, view.offset);
                    for line in &lines {
                        view.index.absorb(line);
                    }
                    view.offset = offset;
                }
            }
            (_, journal) => self.view = Some(View::read(&self.base, journal)),
        }
        &self.view.as_ref().expect("a view was just read").index
    }
}

/// The publisher's index, and its two files.
pub struct Publisher {
    index: Index,
    base: PathBuf,
    journal: PathBuf,
    /// Records pushed and not yet on disk, encoded, in order.
    pending: Vec<String>,
    /// Whether the journal on disk extends the base on disk, so that a line
    /// appended to it is a line readers will apply.
    journal_live: bool,
    journal_records: usize,
    journal_bytes: u64,
}

impl Publisher {
    /// Takes up where the files leave off. Writes nothing: a process that is
    /// not the publisher opens them too.
    pub fn open(path: &Path) -> Self {
        Self {
            index: Index::load(path),
            base: path.to_path_buf(),
            journal: journal::path_for(path),
            pending: Vec::new(),
            journal_live: false,
            journal_records: 0,
            journal_bytes: 0,
        }
    }

    pub fn push_events(&mut self, events: &[Event], now: u64) -> bool {
        let before = self.index.generation;
        if !self.index.push_events(events, now) {
            return false;
        }
        // Pruning takes the oldest records, so what was just pushed is still
        // here to be journalled — unless the new records were themselves
        // past keeping, and went as they arrived. Readers have to be told
        // the floor moved over records they will never be shown, and a
        // journal can only add records. The next publish folds instead.
        if self.index.floor > before.saturating_add(1) {
            self.journal_live = false;
        }
        let fresh = self
            .index
            .records
            .iter()
            .rev()
            .take_while(|record| {
                record
                    .get("generation")
                    .and_then(Value::as_u64)
                    .is_some_and(|generation| generation > before)
            })
            .count();
        let from = self.index.records.len() - fresh;
        self.pending
            .extend(self.index.records[from..].iter().map(Value::to_string));
        true
    }

    /// Put on disk what was pushed since the last publish.
    ///
    /// Normally an append of those records. The base is rewritten once the
    /// journal amounts to an eighth of what the index may hold, which is how
    /// far the files are allowed to run past the limits.
    pub fn publish(&mut self, now: u64) -> bool {
        if self.journal_live {
            if self.pending.is_empty() {
                return true;
            }
            let limits = self.index.limits;
            let room = self.journal_records < (limits.max_records / DRIFT).max(1)
                && self.journal_bytes < (limits.max_bytes / DRIFT) as u64;
            if room {
                if let Some(bytes) = journal::append(&self.journal, &self.pending) {
                    self.journal_records += self.pending.len();
                    self.journal_bytes += bytes;
                    self.pending.clear();
                    return true;
                }
            }
            // Full, or an append failed part-way and nothing after it can
            // be trusted. Either way the fold does not need the journal.
            self.journal_live = false;
        }
        self.fold(now)
    }

    /// Rewrite the base from memory, pruned, and start the journal again.
    ///
    /// Pruned here and not only on a push: what was loaded is the files'
    /// lazier view, and a publisher restarted often enough never to fill a
    /// journal would otherwise write that view back a journal longer each
    /// time, without limit.
    pub fn fold(&mut self, now: u64) -> bool {
        self.index.prune(now);
        let token = journal::token();
        if !journal::replace(&self.base, &self.index.document(Some(&token)), true) {
            return false;
        }
        // The base holds everything now, whatever becomes of the journal.
        self.pending.clear();
        self.journal_records = 0;
        self.journal_bytes = 0;
        self.journal_live = journal::start(&self.journal, &token);
        true
    }
}

/// `pruned_epoch` for a file written before the field existed.
///
/// With `floor == 1` nothing was ever discarded, so `None` is exact. Past
/// that, the discarded timestamps are unknowable, and the only sound value is
/// "anything", `u64::MAX` — but the watermark never decreases, so that would
/// turn every later `newest_since` miss into `Expired` for good, including
/// the ordinary `wait --since` issued before the turn it names has ended.
/// Instead take the newest retained timestamp. Every discarded record precedes
/// every retained one in generation, so this covers each of them unless its
/// timestamp is newer than the whole retained window, and it is strictly more
/// conservative than the rule it replaces, which trusted the *first* retained
/// record's. With nothing retained there is nothing to bound by; `None` keeps
/// the old answer, `Pending`, for that case.
fn legacy_pruned_epoch(floor: u64, records: &[Value]) -> Option<u64> {
    if floor <= 1 {
        return None;
    }
    records.iter().filter_map(record_epoch).max()
}

fn record_epoch(record: &Value) -> Option<u64> {
    record
        .get("ts")
        .and_then(Value::as_str)
        .and_then(event::iso_to_epoch)
        .or_else(|| record.get("retained_at").and_then(Value::as_u64))
}

/// The latest instant, in epoch milliseconds, at which a record's turn can
/// have ended. A timestamp to the millisecond or finer is taken as it stands;
/// a coarser one could mean anywhere in its last unit and is read as the end
/// of it, so that `newest_since` never skips a turn because its source
/// rounded. `retained_at` is whole seconds.
fn record_latest_ms(record: &Value) -> Option<u64> {
    if let Some(ts) = record.get("ts").and_then(Value::as_str) {
        if let Some(secs) = event::iso_to_epoch(ts) {
            // `iso_to_epoch` accepted the first 19 bytes, all ASCII, so this
            // is a char boundary.
            return Some(secs * 1000 + latest_ms_of_fraction(&ts[19..]));
        }
    }
    record
        .get("retained_at")
        .and_then(Value::as_u64)
        .map(|secs| secs.saturating_mul(1000).saturating_add(999))
}

/// Milliseconds into the second, rounded up past what the digits after `.`
/// leave unsaid: none gives 999, `.1` gives 199, `.123456` gives 123.
fn latest_ms_of_fraction(rest: &str) -> u64 {
    let digits = rest.strip_prefix('.').unwrap_or("");
    let mut ms = 0;
    let mut unit = 1000;
    for c in digits.bytes().take_while(u8::is_ascii_digit).take(3) {
        unit /= 10;
        ms += u64::from(c - b'0') * unit;
    }
    ms + unit - 1
}

fn clamp_result(record: &mut Value) {
    let Some(object) = record.as_object_mut() else {
        return;
    };
    let Some(full) = object.get("result_full").and_then(Value::as_str) else {
        return;
    };
    if full.len() <= MAX_RESULT_BYTES {
        return;
    }
    let mut end = MAX_RESULT_BYTES;
    while !full.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = full[..end].to_string();
    truncated.push_str("\n[agentbus: completion truncated]");
    object.insert("result_full".into(), json!(truncated));
    object.insert("result_truncated".into(), json!(true));
}

pub fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seconds past 12:00:00, carried into the minutes: iso_to_epoch rejects
    /// a seconds field of 60 or more.
    fn stamp(second: u64) -> String {
        format!("2026-08-09T12:{:02}:{:02}Z", second / 60, second % 60)
    }

    fn completion(session: &str, second: u64) -> Event {
        Event {
            ts: stamp(second),
            source: "test",
            session: session.into(),
            kind: Kind::TurnEnd {
                duration_ms: Some(1),
                result: Some(format!("answer {second}")),
                result_full: Some(format!("answer {second}")),
            },
        }
    }

    #[test]
    fn first_after_returns_the_first_new_matching_completion() {
        let now = event::iso_to_epoch("2026-08-09T12:01:00Z").unwrap();
        let mut index = Index::default();
        index.push_events(&[completion("a", 1), completion("b", 2)], now);
        let watermark = index.generation;
        index.push_events(&[completion("a", 3), completion("a", 4)], now);
        let Lookup::Found(record) = index.first_after("a", watermark) else {
            panic!("completion not found");
        };
        assert_eq!(
            record.get("result").and_then(Value::as_str),
            Some("answer 3")
        );
    }

    #[test]
    fn retention_exposes_an_explicit_generation_floor() {
        let now = event::iso_to_epoch("2026-08-09T12:01:00Z").unwrap();
        let mut index = Index::with_limits(Limits {
            max_age_secs: u64::MAX,
            max_records: 2,
            max_bytes: usize::MAX,
        });
        index.push_events(
            &[completion("a", 1), completion("a", 2), completion("a", 3)],
            now,
        );
        assert_eq!(index.floor, 2);
        assert_eq!(index.first_after("a", 0), Lookup::Expired { floor: 2 });
    }

    /// bn-3s2. Retention is by generation, so with one record kept the
    /// retained `b` is older than the discarded `a`; the old check compared
    /// `since` with `b`'s timestamp and answered Pending, and `wait` then
    /// blocked and returned a's *next* answer as this one.
    #[test]
    fn newest_since_expires_when_a_newer_answer_was_pruned_behind_an_older_one() {
        let now = event::iso_to_epoch("2026-08-09T12:01:00Z").unwrap();
        let mut index = Index::with_limits(Limits {
            max_age_secs: u64::MAX,
            max_records: 1,
            max_bytes: usize::MAX,
        });
        index.push_events(&[completion("a", 50), completion("b", 10)], now);
        let since = event::iso_to_epoch("2026-08-09T12:00:30Z").unwrap();
        assert_eq!(
            index.newest_since("a", since * 1000),
            Lookup::Expired { floor: 2 }
        );
        let reloaded = Index::decode(&index.encode());
        assert_eq!(
            reloaded.newest_since("a", since * 1000),
            Lookup::Expired { floor: 2 }
        );
        // Newer than anything discarded: still an honest wait.
        let later = event::iso_to_epoch("2026-08-09T12:00:51Z").unwrap();
        assert_eq!(index.newest_since("a", later * 1000), Lookup::Pending);
    }

    /// bn-m77. Two turns of one session end in the same second, and the
    /// caller marks `since` between them, as a supervisor does when it sends
    /// the next prompt straight after the last wait returned. Only the later
    /// turn is an answer to it.
    #[test]
    fn newest_since_tells_apart_two_turns_in_the_same_second() {
        let turn = |ts: &str, text: &str| Event {
            ts: ts.into(),
            source: "test",
            session: "a".into(),
            kind: Kind::TurnEnd {
                duration_ms: Some(1),
                result: Some(text.into()),
                result_full: Some(text.into()),
            },
        };
        let second = event::iso_to_epoch("2026-08-09T12:00:55Z").unwrap() * 1000;
        let mut index = Index::default();
        index.push_events(&[turn("2026-08-09T12:00:55.199Z", "three")], second / 1000);
        let between = second + 400;
        assert_eq!(index.newest_since("a", between), Lookup::Pending);
        index.push_events(&[turn("2026-08-09T12:00:55.873Z", "four")], second / 1000);
        let Lookup::Found(record) = index.newest_since("a", between) else {
            panic!("the later turn was not found");
        };
        assert_eq!(record["result"], json!("four"));
        // A whole-second mark cannot tell them apart and still admits both,
        // the newest first.
        let Lookup::Found(record) = index.newest_since("a", second) else {
            panic!("a whole-second mark missed the turns in its second");
        };
        assert_eq!(record["result"], json!("four"));
    }

    #[test]
    fn a_coarse_timestamp_is_read_as_the_end_of_its_last_unit() {
        assert_eq!(latest_ms_of_fraction("Z"), 999);
        assert_eq!(latest_ms_of_fraction(""), 999);
        assert_eq!(latest_ms_of_fraction(".1Z"), 199);
        assert_eq!(latest_ms_of_fraction(".12Z"), 129);
        assert_eq!(latest_ms_of_fraction(".123Z"), 123);
        assert_eq!(latest_ms_of_fraction(".123456789Z"), 123);
        assert_eq!(latest_ms_of_fraction(".Z"), 999);
        let at = |ts: &str| record_latest_ms(&json!({ "ts": ts }));
        let second = event::iso_to_epoch("2026-08-09T12:00:55Z").unwrap() * 1000;
        assert_eq!(at("2026-08-09T12:00:55Z"), Some(second + 999));
        assert_eq!(at("2026-08-09T12:00:55.042Z"), Some(second + 42));
        assert_eq!(
            record_latest_ms(&json!({ "ts": "", "retained_at": 7 })),
            Some(7999)
        );
    }

    #[test]
    fn legacy_file_without_pruned_epoch_takes_the_newest_retained_timestamp() {
        let at =
            |second: u64| event::iso_to_epoch(&format!("2026-08-09T12:00:{second:02}Z")).unwrap();
        let legacy = |floor: u64| {
            json!({
                "version": VERSION,
                "generation": 3,
                "floor": floor,
                "records": [
                    {"ts": "2026-08-09T12:00:40Z", "session": "b", "generation": 2},
                    {"ts": "2026-08-09T12:00:20Z", "session": "b", "generation": 3},
                ],
            })
            .to_string()
        };
        assert_eq!(Index::decode(&legacy(2)).pruned_epoch, Some(at(40)));
        assert_eq!(
            Index::decode(&legacy(2)).newest_since("a", at(30) * 1000),
            Lookup::Expired { floor: 2 }
        );
        assert_eq!(
            Index::decode(&legacy(2)).newest_since("a", at(41) * 1000),
            Lookup::Pending
        );
        assert_eq!(Index::decode(&legacy(1)).pruned_epoch, None);
    }

    #[test]
    fn a_pruned_record_without_any_timestamp_does_not_move_the_watermark() {
        let text = json!({
            "version": VERSION,
            "generation": 1,
            "floor": 1,
            "pruned_epoch": null,
            "records": [{"session": "a", "generation": 1}],
        })
        .to_string();
        let mut index = Index::decode(&text);
        index.limits.max_records = 0;
        index.prune(0);
        assert_eq!((index.floor, index.pruned_epoch), (2, None));
        assert_eq!(index.newest_since("a", 0), Lookup::Pending);
    }

    #[test]
    fn atomic_file_round_trip_preserves_generation() {
        let now = event::iso_to_epoch("2026-08-09T12:01:00Z").unwrap();
        let mut index = Index::default();
        index.push_events(&[completion("a", 1)], now);
        let dir = std::env::temp_dir().join(format!("agentbus-completion-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("completions.json");
        assert!(index.write_atomic(&path));
        let loaded = Index::load(&path);
        assert_eq!(loaded.generation, 1);
        assert!(matches!(loaded.first_after("a", 0), Lookup::Found(_)));
    }

    fn at(second: u64) -> u64 {
        event::iso_to_epoch(&stamp(second)).unwrap()
    }

    fn unbounded() -> Limits {
        Limits {
            max_age_secs: u64::MAX,
            max_records: usize::MAX,
            max_bytes: usize::MAX,
        }
    }

    /// bn-351. A record exactly `max_age_secs` old is retained; one second
    /// older is pruned.
    #[test]
    fn age_cutoff_keeps_a_record_exactly_max_age_old() {
        let limits = Limits {
            max_age_secs: 20,
            ..unbounded()
        };
        let mut index = Index::with_limits(limits);
        index.push_events(&[completion("a", 10)], at(30));
        assert_eq!(index.records.len(), 1);
        assert_eq!(index.floor, 1);

        let mut index = Index::with_limits(limits);
        index.push_events(&[completion("a", 10)], at(31));
        assert!(index.records.is_empty());
        assert_eq!((index.floor, index.pruned_epoch), (2, Some(at(10))));
    }

    /// Records are ordered by generation, not time, so age pruning stops at
    /// the first record that is young enough, even with an older one behind.
    #[test]
    fn age_pruning_stops_at_a_young_front_record() {
        let mut index = Index::with_limits(Limits {
            max_age_secs: 20,
            ..unbounded()
        });
        index.push_events(&[completion("a", 50), completion("b", 10)], at(60));
        assert_eq!(index.records.len(), 2);
        assert_eq!((index.floor, index.pruned_epoch), (1, None));
        // Once the front expires the old record behind it goes too.
        index.push_events(&[completion("c", 55)], at(71));
        assert_eq!(index.records.len(), 1);
        assert_eq!(index.floor, 3);
    }

    #[test]
    fn record_cap_keeps_exactly_max_records() {
        let mut index = Index::with_limits(Limits {
            max_records: 3,
            ..unbounded()
        });
        index.push_events(&[completion("a", 1), completion("a", 2)], at(30));
        assert_eq!(index.records.len(), 2);
        index.push_events(&[completion("a", 3)], at(30));
        assert_eq!((index.records.len(), index.floor), (3, 1));
        index.push_events(&[completion("a", 4)], at(30));
        assert_eq!((index.records.len(), index.floor), (3, 2));
    }

    /// Three records of equal shape, with the encoded length of the index at
    /// each of 3, 2 and 1 retained records.
    fn sized_index() -> (Index, [usize; 3]) {
        let mut index = Index::with_limits(unbounded());
        index.push_events(
            &[completion("a", 1), completion("a", 2), completion("a", 3)],
            at(30),
        );
        let mut probe = index.clone();
        let full = probe.encode().len();
        probe.remove_oldest();
        let two = probe.encode().len();
        probe.remove_oldest();
        let one = probe.encode().len();
        assert!(one < two && two < full);
        (index, [full, two, one])
    }

    fn pruned_to(max_bytes: usize) -> Index {
        let (mut index, _) = sized_index();
        index.limits.max_bytes = max_bytes;
        index.prune(at(30));
        index
    }

    #[test]
    fn byte_cap_keeps_an_index_exactly_at_the_limit() {
        let (_, [full, two, one]) = sized_index();
        for (max_bytes, kept) in [(full, 3), (full - 1, 2), (two, 2), (two - 1, 1), (one, 1)] {
            let index = pruned_to(max_bytes);
            assert_eq!(index.records.len(), kept, "max_bytes {max_bytes}");
            if kept > 1 {
                assert!(index.encode().len() <= max_bytes);
            }
        }
    }

    #[test]
    fn byte_cap_prunes_oldest_first_and_records_the_floor() {
        let (_, [_, two, _]) = sized_index();
        let index = pruned_to(two - 1);
        assert_eq!(index.floor, 3);
        assert_eq!(index.pruned_epoch, Some(at(2)));
        assert_eq!(index.records[0]["generation"], json!(3));
    }

    #[test]
    fn byte_cap_never_prunes_the_last_record() {
        let (_, [_, _, one]) = sized_index();
        for max_bytes in [one - 1, 1, 0] {
            let index = pruned_to(max_bytes);
            assert_eq!(index.records.len(), 1, "max_bytes {max_bytes}");
            assert!(index.encode().len() > max_bytes);
            assert_eq!(index.records[0]["generation"], json!(3));
        }
        // A lone record over the cap survives a push too.
        let mut index = Index::with_limits(Limits {
            max_bytes: 0,
            ..unbounded()
        });
        index.push_events(&[completion("a", 1)], at(30));
        assert_eq!(index.records.len(), 1);
    }

    /// bn-wo6: `Index` checked against an unbounded reference log.
    ///
    /// The contract `wait` rests on. With `r` the first reference record for
    /// `s` with generation above `w`, `first_after(s, w)` is `Expired` exactly
    /// when some record above `w` has been discarded (`w + 1 < floor`), and
    /// otherwise `Found(r)` when `r` exists and `Pending` when it does not.
    /// So it never answers `Pending` over a discarded `r`, and never with a
    /// record other than `r`.
    ///
    /// With `r` the newest (highest-generation, the order turns were
    /// published in) reference record for `s` that can have ended at or
    /// after `since` (a whole-second stamp covering its whole second),
    /// `newest_since(s, since)` is:
    ///   - `Found(r)` if `r` is retained, and nothing else will do;
    ///   - `Expired` if `r` was discarded;
    ///   - with no `r`, `Pending`, or `Expired` provided some discarded record
    ///     of *any* session has a timestamp in or after `since`'s second. The
    ///     index keeps one watermark rather than one per session, and in whole
    ///     seconds, so it may refuse a wait it could have kept; it must never
    ///     keep one it should refuse.
    ///
    /// Every `Expired` carries the index's current floor.
    ///
    /// After every step the structure holds: retained generations strictly
    /// increase within `[floor, generation]` and match the reference record
    /// of the same generation; everything below `floor` was discarded, so
    /// retention is a suffix; `pruned_epoch` is the newest discarded
    /// timestamp; and generation, floor and pruned_epoch never decrease.
    ///
    /// Sampled rather than proved, deliberately. Each operation preserves
    /// this on its own — push, prune, encode/load and the two reads each take
    /// a state satisfying it to one that does, and the monotone parts compose
    /// by transitivity — so there is no inductive content a deductive
    /// verifier would add beyond bookkeeping, and short random sequences with
    /// small limits exercise every step from every shape of state that
    /// matters.
    mod model {
        use super::*;
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestCaseError, TestRunner};
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        const SESSIONS: [&str; 3] = ["a", "b", "c"];

        fn base() -> u64 {
            event::iso_to_epoch("2026-08-09T12:00:00Z").unwrap()
        }

        #[derive(Clone, Debug)]
        enum Stamp {
            At(u64),
            /// Milliseconds past 12:00:00, written to the millisecond.
            AtMs(u64),
            Empty,
            Garbage,
        }

        #[derive(Clone, Debug)]
        struct Ev {
            session: usize,
            stamp: Stamp,
            turn_end: bool,
            long: bool,
        }

        /// A watermark either absolute or counted back from the current
        /// generation, since with a retained window of a few records an
        /// absolute one rarely lands inside it.
        #[derive(Clone, Debug)]
        enum Mark {
            At(u64),
            Back(u64),
        }

        #[derive(Clone, Debug)]
        enum Op {
            Push { events: Vec<Ev>, now: u64 },
            RoundTrip,
            FirstAfter { session: usize, watermark: Mark },
            NewestSince { session: usize, since: u64 },
        }

        struct Reference {
            generation: u64,
            session: String,
            epoch: u64,
            latest_ms: u64,
            marker: String,
        }

        /// How often each outcome the property is about was reached, so a
        /// generator that stopped producing it fails loudly instead of
        /// passing vacuously.
        #[derive(Default)]
        struct Seen {
            pruned: AtomicUsize,
            first_found: AtomicUsize,
            first_pending: AtomicUsize,
            first_expired: AtomicUsize,
            since_found: AtomicUsize,
            since_pending: AtomicUsize,
            since_expired_required: AtomicUsize,
            since_expired_allowed: AtomicUsize,
            since_pruned_behind_older: AtomicUsize,
        }

        fn stamp() -> impl Strategy<Value = Stamp> {
            prop_oneof![
                5 => (0u64..90).prop_map(Stamp::At),
                3 => (0u64..90_000).prop_map(Stamp::AtMs),
                1 => Just(Stamp::Empty),
                1 => Just(Stamp::Garbage),
            ]
        }

        fn ev() -> impl Strategy<Value = Ev> {
            (
                0..SESSIONS.len(),
                stamp(),
                prop::bool::weighted(0.8),
                prop::bool::weighted(0.1),
            )
                .prop_map(|(session, stamp, turn_end, long)| Ev {
                    session,
                    stamp,
                    turn_end,
                    long,
                })
        }

        /// Watermarks and `since` values reach below the floor, exactly onto
        /// retained generations and timestamps, and past the end.
        fn op() -> impl Strategy<Value = Op> {
            prop_oneof![
                4 => (prop::collection::vec(ev(), 0..5), 0u64..200)
                    .prop_map(|(events, now)| Op::Push { events, now: base() + now }),
                1 => Just(Op::RoundTrip),
                3 => (
                    0..SESSIONS.len(),
                    prop_oneof![
                        4 => (0u64..40).prop_map(Mark::At),
                        1 => Just(Mark::At(u64::MAX)),
                        5 => (0u64..8).prop_map(Mark::Back),
                    ],
                )
                    .prop_map(|(session, watermark)| Op::FirstAfter { session, watermark }),
                3 => (
                    0..SESSIONS.len(),
                    prop_oneof![
                        9 => (0u64..100, prop_oneof![Just(0u64), Just(999u64), 0u64..1000])
                            .prop_map(|(s, ms)| (base() + s) * 1000 + ms),
                        1 => Just(0u64),
                    ],
                )
                    .prop_map(|(session, since)| Op::NewestSince { session, since }),
            ]
        }

        fn limits() -> impl Strategy<Value = Limits> {
            (5u64..120, 1usize..5, 250usize..1500).prop_map(
                |(max_age_secs, max_records, max_bytes)| Limits {
                    max_age_secs,
                    max_records,
                    max_bytes,
                },
            )
        }

        fn to_event(e: &Ev, marker: &str) -> Event {
            let ts = match e.stamp {
                Stamp::At(offset) => {
                    format!("2026-08-09T12:{:02}:{:02}Z", offset / 60, offset % 60)
                }
                Stamp::AtMs(offset) => {
                    let (s, ms) = (offset / 1000, offset % 1000);
                    format!("2026-08-09T12:{:02}:{:02}.{ms:03}Z", s / 60, s % 60)
                }
                Stamp::Empty => String::new(),
                Stamp::Garbage => "yesterday-ish".into(),
            };
            let text = if e.long {
                format!("{marker} {}", "x".repeat(400))
            } else {
                marker.to_string()
            };
            Event {
                ts,
                source: "test",
                session: SESSIONS[e.session].into(),
                kind: if e.turn_end {
                    Kind::TurnEnd {
                        duration_ms: Some(1),
                        result: Some(marker.to_string()),
                        result_full: Some(text),
                    }
                } else {
                    Kind::Prompt { text }
                },
            }
        }

        /// The exact end, in epoch milliseconds, of a turn stamped to the
        /// millisecond; `None` for anything coarser.
        fn exact_ms(event: &Event) -> Option<u64> {
            let (_, fraction) = event.ts.split_once('.')?;
            let ms: u64 = fraction.strip_suffix('Z')?.parse().ok()?;
            Some(event::iso_to_epoch(&event.ts)? * 1000 + ms)
        }

        fn generation_of(record: &Value) -> u64 {
            record.get("generation").and_then(Value::as_u64).unwrap()
        }

        fn is(found: &Value, reference: &Reference) -> bool {
            generation_of(found) == reference.generation
                && found.get("session").and_then(Value::as_str) == Some(reference.session.as_str())
                && found.get("result").and_then(Value::as_str) == Some(reference.marker.as_str())
        }

        fn run(limits: Limits, ops: &[Op], seen: &Seen) -> Result<(), TestCaseError> {
            let mut index = Index::with_limits(limits);
            let mut log: Vec<Reference> = Vec::new();
            let mut previous = (index.generation, index.floor, index.pruned_epoch);
            let mut markers = 0usize;

            for op in ops {
                match op {
                    Op::Push { events, now } => {
                        let before = index.records.len();
                        let batch: Vec<Event> = events
                            .iter()
                            .map(|e| {
                                markers += 1;
                                to_event(e, &format!("m{markers}"))
                            })
                            .collect();
                        for event in &batch {
                            if let Kind::TurnEnd { result, .. } = &event.kind {
                                let epoch = event::iso_to_epoch(&event.ts).unwrap_or(*now);
                                let latest_ms = match exact_ms(event) {
                                    Some(ms) => ms,
                                    None => epoch * 1000 + 999,
                                };
                                log.push(Reference {
                                    generation: log.len() as u64 + 1,
                                    session: event.session.clone(),
                                    epoch,
                                    latest_ms,
                                    marker: result.clone().unwrap(),
                                });
                            }
                        }
                        let changed = index.push_events(&batch, *now);
                        prop_assert_eq!(
                            changed,
                            batch.iter().any(|e| matches!(e.kind, Kind::TurnEnd { .. }))
                        );
                        let added = log.len() as u64 - previous.0;
                        if index.records.len() < before + added as usize {
                            seen.pruned.fetch_add(1, Relaxed);
                        }
                        prop_assert!(index.records.len() <= limits.max_records);
                        prop_assert!(
                            index.records.len() == 1 || index.encode().len() <= limits.max_bytes,
                            "{} records encode to {} bytes over {}",
                            index.records.len(),
                            index.encode().len(),
                            limits.max_bytes
                        );
                    }
                    Op::RoundTrip => {
                        let mut loaded = Index::decode(&index.encode());
                        // `load` resets limits to the defaults, which would
                        // stop pruning; the publisher has its own, so reapply.
                        loaded.limits = limits;
                        prop_assert_eq!(loaded.generation, index.generation);
                        prop_assert_eq!(loaded.floor, index.floor);
                        prop_assert_eq!(loaded.pruned_epoch, index.pruned_epoch);
                        prop_assert_eq!(&loaded.records, &index.records);
                        index = loaded;
                    }
                    Op::FirstAfter { session, watermark } => {
                        let session = SESSIONS[*session];
                        let watermark = &match watermark {
                            Mark::At(w) => *w,
                            Mark::Back(k) => index.generation.saturating_sub(*k),
                        };
                        let floor = model_floor(&index, &log);
                        let got = index.first_after(session, *watermark);
                        let first = log
                            .iter()
                            .find(|r| r.session == session && r.generation > *watermark);
                        if watermark.saturating_add(1) < floor {
                            prop_assert_eq!(got, Lookup::Expired { floor: index.floor });
                            seen.first_expired.fetch_add(1, Relaxed);
                        } else if let Some(first) = first {
                            match got {
                                Lookup::Found(found) => prop_assert!(
                                    is(&found, first),
                                    "first_after({}, {}) = gen {}, reference gen {}",
                                    session,
                                    watermark,
                                    generation_of(&found),
                                    first.generation
                                ),
                                other => prop_assert!(
                                    false,
                                    "first_after({}, {}) = {:?}, reference gen {}",
                                    session,
                                    watermark,
                                    other,
                                    first.generation
                                ),
                            }
                            seen.first_found.fetch_add(1, Relaxed);
                        } else {
                            prop_assert_eq!(got, Lookup::Pending);
                            seen.first_pending.fetch_add(1, Relaxed);
                        }
                    }
                    Op::NewestSince { session, since } => {
                        let session = SESSIONS[*session];
                        let floor = model_floor(&index, &log);
                        let got = index.newest_since(session, *since);
                        let newest = log
                            .iter()
                            .rev()
                            .find(|r| r.session == session && r.latest_ms >= *since);
                        let pruned_since = log
                            .iter()
                            .any(|r| r.generation < floor && r.epoch >= *since / 1000);
                        match (newest, got) {
                            (Some(newest), Lookup::Found(found)) => {
                                prop_assert!(
                                    newest.generation >= floor,
                                    "found a discarded record"
                                );
                                prop_assert!(
                                    is(&found, newest),
                                    "newest_since({}, {}) = gen {}, reference gen {}",
                                    session,
                                    since,
                                    generation_of(&found),
                                    newest.generation
                                );
                                seen.since_found.fetch_add(1, Relaxed);
                            }
                            (Some(newest), Lookup::Expired { floor: reported }) => {
                                prop_assert!(
                                    newest.generation < floor,
                                    "Expired over retained gen {}",
                                    newest.generation
                                );
                                prop_assert_eq!(reported, index.floor);
                                seen.since_expired_required.fetch_add(1, Relaxed);
                                let older_first = index
                                    .records
                                    .first()
                                    .and_then(record_epoch)
                                    .is_some_and(|first| *since / 1000 >= first);
                                if older_first {
                                    seen.since_pruned_behind_older.fetch_add(1, Relaxed);
                                }
                            }
                            (None, Lookup::Pending) => {
                                seen.since_pending.fetch_add(1, Relaxed);
                            }
                            (None, Lookup::Expired { floor: reported }) => {
                                prop_assert!(pruned_since, "newest_since({}, {}) Expired with nothing discarded at or after it", session, since);
                                prop_assert_eq!(reported, index.floor);
                                seen.since_expired_allowed.fetch_add(1, Relaxed);
                            }
                            (newest, got) => prop_assert!(
                                false,
                                "newest_since({}, {}) = {:?}, reference gen {:?}, floor {}",
                                session,
                                since,
                                got,
                                newest.map(|r| r.generation),
                                floor
                            ),
                        }
                    }
                }

                // Structure, after every step.
                prop_assert_eq!(index.generation, log.len() as u64);
                let mut last = index.floor.saturating_sub(1);
                for record in &index.records {
                    let generation = generation_of(record);
                    prop_assert!(
                        generation > last,
                        "retained generations out of order or below floor"
                    );
                    prop_assert!(generation <= index.generation);
                    prop_assert!(
                        is(record, &log[generation as usize - 1]),
                        "retained gen {} differs from the reference",
                        generation
                    );
                    last = generation;
                }
                let floor = model_floor(&index, &log);
                prop_assert_eq!(
                    index.floor,
                    floor,
                    "floor is not one past the newest discarded generation"
                );
                let pruned_epoch = log
                    .iter()
                    .filter(|r| r.generation < floor)
                    .map(|r| r.epoch)
                    .max();
                prop_assert_eq!(index.pruned_epoch, pruned_epoch);
                let now = (index.generation, index.floor, index.pruned_epoch);
                prop_assert!(
                    now.0 >= previous.0 && now.1 >= previous.1 && now.2 >= previous.2,
                    "regressed: {:?} -> {:?}",
                    previous,
                    now
                );
                previous = now;
            }
            Ok(())
        }

        /// One past the newest reference generation the index no longer
        /// holds, computed from the reference rather than read off `floor`.
        fn model_floor(index: &Index, log: &[Reference]) -> u64 {
            let retained: std::collections::BTreeSet<u64> =
                index.records.iter().map(generation_of).collect();
            log.iter()
                .map(|r| r.generation)
                .filter(|g| !retained.contains(g))
                .max()
                .map_or(1, |g| g + 1)
        }

        #[test]
        fn index_agrees_with_an_unbounded_reference_log() {
            let seen = Seen::default();
            let mut runner = TestRunner::new(Config {
                cases: 512,
                ..Config::default()
            });
            let strategy = (limits(), prop::collection::vec(op(), 1..60));
            runner
                .run(&strategy, |(limits, ops)| run(limits, &ops, &seen))
                .unwrap();

            let counts = [
                ("pruned", &seen.pruned),
                ("first_after Found", &seen.first_found),
                ("first_after Pending", &seen.first_pending),
                ("first_after Expired", &seen.first_expired),
                ("newest_since Found", &seen.since_found),
                ("newest_since Pending", &seen.since_pending),
                (
                    "newest_since Expired over a discarded answer",
                    &seen.since_expired_required,
                ),
                (
                    "newest_since Expired, answer discarded behind an older retained record",
                    &seen.since_pruned_behind_older,
                ),
                (
                    "newest_since Expired with no answer",
                    &seen.since_expired_allowed,
                ),
            ];
            for (what, count) in counts {
                assert!(count.load(Relaxed) > 0, "generator never reached: {what}");
            }
        }
    }

    fn pushed_result(full: &str) -> Value {
        let now = event::iso_to_epoch("2026-08-09T12:01:00Z").unwrap();
        let mut event = completion("a", 1);
        event.kind = Kind::TurnEnd {
            duration_ms: Some(1),
            result: Some("preview".into()),
            result_full: Some(full.into()),
        };
        let mut index = Index::default();
        index.push_events(&[event], now);
        index.records.last().cloned().expect("record retained")
    }

    const TRUNCATION_MARKER: &str = "\n[agentbus: completion truncated]";

    #[test]
    fn result_limit_is_one_mebibyte() {
        assert_eq!(MAX_RESULT_BYTES, 1_048_576);
    }

    #[test]
    fn result_full_over_the_limit_is_cut_and_marked() {
        let full = "x".repeat(MAX_RESULT_BYTES + 1);
        let record = pushed_result(&full);
        let kept = record["result_full"].as_str().unwrap();
        assert_eq!(
            kept,
            format!("{}{TRUNCATION_MARKER}", &full[..MAX_RESULT_BYTES])
        );
        assert_eq!(record["result_truncated"], json!(true));
        // The preview is a separate field the clamp never reads or changes.
        assert_eq!(record["result"], json!("preview"));
    }

    #[test]
    fn result_full_cut_ends_on_the_last_char_boundary_before_the_limit() {
        // A 3-byte character starting one byte before the limit straddles it.
        let mut full = "x".repeat(MAX_RESULT_BYTES - 1);
        full.push('€');
        full.push_str("tail");
        assert!(!full.is_char_boundary(MAX_RESULT_BYTES));
        let record = pushed_result(&full);
        let kept = record["result_full"].as_str().unwrap();
        let prefix = kept.strip_suffix(TRUNCATION_MARKER).expect("marker");
        assert_eq!(prefix.len(), MAX_RESULT_BYTES - 1);
        assert_eq!(prefix, &full[..MAX_RESULT_BYTES - 1]);
        assert_eq!(record["result_truncated"], json!(true));
    }

    #[test]
    fn result_full_at_the_limit_is_untouched() {
        let full = "x".repeat(MAX_RESULT_BYTES);
        let record = pushed_result(&full);
        assert_eq!(record["result_full"], json!(full));
        assert!(record.get("result_truncated").is_none());
    }

    /// The index as two files: what the publisher writes, and what a reader
    /// makes of it, including the states a crash or another build leaves.
    mod files {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        const NOW: u64 = 30;

        fn now() -> u64 {
            at(NOW)
        }

        fn fresh(name: &str) -> PathBuf {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "agentbus-completion-files-{}-{name}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir.join("completions.json")
        }

        /// A publisher as the observer starts one: opened, then folded.
        fn started(path: &Path, limits: Limits) -> Publisher {
            let mut publisher = Publisher::open(path);
            publisher.index.limits = limits;
            assert!(publisher.fold(now()));
            publisher
        }

        fn push(publisher: &mut Publisher, session: &str, count: u64) {
            let events: Vec<Event> = (0..count).map(|n| completion(session, n)).collect();
            assert!(publisher.push_events(&events, now()));
            assert!(publisher.publish(now()));
        }

        fn generations(index: &Index) -> Vec<u64> {
            index
                .records
                .iter()
                .map(|record| record["generation"].as_u64().unwrap())
                .collect()
        }

        fn up_to(records: usize) -> Limits {
            Limits {
                max_records: records,
                ..unbounded()
            }
        }

        #[test]
        fn a_turn_ending_is_appended_and_the_base_left_alone() {
            let path = fresh("append");
            let mut publisher = started(&path, Limits::default());
            let base = Stamp::of(&path);
            push(&mut publisher, "a", 1);
            assert_eq!(Stamp::of(&path), base, "the base was rewritten");
            let loaded = Index::load(&path);
            assert_eq!(loaded.generation, 1);
            assert!(matches!(loaded.first_after("a", 0), Lookup::Found(_)));
            // The base alone, as a build without journals reads it, does not
            // have the record yet. That is the cost of not rewriting it.
            let base_only = Index::decode(&std::fs::read_to_string(&path).unwrap());
            assert_eq!(base_only.generation, 0);
        }

        #[test]
        fn a_reader_follows_appends_a_fold_and_a_restart() {
            let path = fresh("follow");
            let mut publisher = started(&path, Limits::default());
            let mut reader = Reader::new(&path);
            assert_eq!(reader.refresh().generation, 0);
            push(&mut publisher, "a", 1);
            assert_eq!(reader.refresh().generation, 1);
            push(&mut publisher, "a", 2);
            assert_eq!(reader.refresh().generation, 3);
            assert!(publisher.fold(now()));
            assert_eq!(generations(reader.refresh()), [1, 2, 3]);
            push(&mut publisher, "a", 1);
            assert_eq!(reader.refresh().generation, 4);

            // The observer restarts between two polls of the same waiter.
            drop(publisher);
            let mut publisher = started(&path, Limits::default());
            push(&mut publisher, "a", 1);
            assert_eq!(generations(reader.refresh()), [1, 2, 3, 4, 5]);
        }

        /// A build from before journals is still running as the observer
        /// while this one is installed and asked to wait.
        #[test]
        fn a_reader_follows_a_publisher_that_only_rewrites_the_base() {
            let path = fresh("legacy-writer");
            let mut index = Index::default();
            index.push_events(&[completion("a", 1)], now());
            assert!(index.write_atomic(&path));
            let mut reader = Reader::new(&path);
            assert_eq!(reader.refresh().generation, 1);
            index.push_events(&[completion("a", 2)], now());
            assert!(index.write_atomic(&path));
            assert_eq!(generations(reader.refresh()), [1, 2]);
        }

        /// The reverse: a build without journals takes over as the observer.
        /// It loads the base alone, so it numbers its own turns from there,
        /// over generations the journal it never read already used.
        #[test]
        fn a_journal_is_ignored_once_its_base_was_rewritten_without_it() {
            let path = fresh("legacy-takeover");
            let mut publisher = started(&path, Limits::default());
            let mut reader = Reader::new(&path);
            push(&mut publisher, "ours", 2);
            assert_eq!(reader.refresh().generation, 2);

            let mut old = Index::decode(&std::fs::read_to_string(&path).unwrap());
            old.push_events(&[completion("theirs", 5)], now());
            assert!(old.write_atomic(&path));
            for index in [reader.refresh().clone(), Index::load(&path)] {
                assert_eq!(generations(&index), [1]);
                assert_eq!(index.records[0]["session"], json!("theirs"));
            }
        }

        /// A fold writes the base and then starts the journal. Stopped
        /// between the two, it leaves the new base beside the journal the
        /// base has already absorbed.
        #[test]
        fn a_fold_stopped_before_its_journal_started_shows_the_new_base() {
            let path = fresh("interrupted");
            let journal = journal::path_for(&path);
            let mut publisher = started(&path, Limits::default());
            push(&mut publisher, "a", 1);
            let absorbed = std::fs::read(&journal).unwrap();
            let mut reader = Reader::new(&path);
            assert_eq!(reader.refresh().generation, 1);

            push(&mut publisher, "a", 1);
            assert!(publisher.fold(now()));
            std::fs::write(&journal, &absorbed).unwrap();
            assert_eq!(generations(&Index::load(&path)), [1, 2]);
            assert_eq!(generations(reader.refresh()), [1, 2]);
            // And once the observer is back, what it publishes is followed.
            let mut publisher = started(&path, Limits::default());
            push(&mut publisher, "a", 1);
            assert_eq!(generations(reader.refresh()), [1, 2, 3]);
        }

        /// The same fold, watched by a waiter that polls in the middle of it
        /// and again after it finishes. The base it holds is already the new
        /// one, so the base no longer changes — and the journal that then
        /// replaces the old one is the only sign there is anything to read.
        /// Missing it leaves the waiter on the base for good, deaf to every
        /// turn that ends until the next fold.
        #[test]
        fn a_reader_that_polled_mid_fold_follows_the_journal_that_fold_starts() {
            let path = fresh("mid-fold");
            let journal = journal::path_for(&path);
            let mut publisher = started(&path, Limits::default());
            push(&mut publisher, "a", 1);
            let mut reader = Reader::new(&path);
            assert_eq!(reader.refresh().generation, 1);

            // The fold's first half: a new base, the old journal still there.
            let old_journal = std::fs::read(&journal).unwrap();
            push(&mut publisher, "a", 1);
            assert!(publisher.fold(now()));
            let new_journal = std::fs::read(&journal).unwrap();
            std::fs::write(&journal, &old_journal).unwrap();
            assert_eq!(generations(reader.refresh()), [1, 2]);

            // Its second half, and then a turn ending.
            assert!(journal::replace(
                &journal,
                std::str::from_utf8(&new_journal).unwrap(),
                false
            ));
            push(&mut publisher, "a", 1);
            assert_eq!(generations(reader.refresh()), [1, 2, 3]);
        }

        /// Whatever journal is lying there when a publisher opens, it has
        /// not started it and may not append to it. Here it is one no base
        /// vouches for, where an appended record would be read by nobody.
        #[test]
        fn a_publisher_never_appends_to_a_journal_it_did_not_start() {
            let path = fresh("foreign-journal");
            let mut publisher = started(&path, Limits::default());
            push(&mut publisher, "a", 1);
            let mut old = Index::decode(&std::fs::read_to_string(&path).unwrap());
            old.push_events(&[completion("theirs", 5)], now());
            assert!(old.write_atomic(&path));

            let mut publisher = Publisher::open(&path);
            assert!(publisher.push_events(&[completion("ours", 6)], now()));
            assert!(publisher.publish(now()));
            let loaded = Index::load(&path);
            assert_eq!(generations(&loaded), [1, 2]);
            assert_eq!(loaded.records[1]["session"], json!("ours"));
        }

        /// A generation only ever goes up. `wait` holds one as its
        /// watermark, so a line that would take it back — read twice, or
        /// written by something else — is not applied.
        #[test]
        fn a_journal_line_cannot_take_the_generation_backwards() {
            let mut index = Index::default();
            index.absorb(r#"{"generation":3,"session":"a"}"#);
            index.absorb(r#"{"generation":3,"session":"again"}"#);
            index.absorb(r#"{"generation":2,"session":"earlier"}"#);
            index.absorb(r#"{"session":"unnumbered"}"#);
            index.absorb("not json");
            assert_eq!((index.generation, generations(&index)), (3, vec![3]));
            index.absorb(r#"{"generation":4,"session":"a"}"#);
            assert_eq!((index.generation, generations(&index)), (4, vec![3, 4]));
        }

        #[test]
        fn a_line_still_being_appended_is_read_once_it_is_whole() {
            let path = fresh("torn");
            let journal = journal::path_for(&path);
            let mut publisher = started(&path, Limits::default());
            push(&mut publisher, "a", 2);
            let whole = std::fs::read(&journal).unwrap();
            let cut = whole.len() - 20;
            std::fs::write(&journal, &whole[..cut]).unwrap();
            let mut reader = Reader::new(&path);
            assert_eq!(reader.refresh().generation, 1);
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&journal)
                .unwrap();
            std::io::Write::write_all(&mut file, &whole[cut..]).unwrap();
            assert_eq!(generations(reader.refresh()), [1, 2]);
        }

        #[test]
        fn the_base_is_rewritten_an_eighth_at_a_time_not_once_per_turn() {
            let path = fresh("eighth");
            let mut publisher = started(&path, up_to(64));
            let mut rewrites = 0;
            let mut base = Stamp::of(&path);
            for turn in 1..=640u64 {
                push(&mut publisher, "a", 1);
                let after = Stamp::of(&path);
                rewrites += usize::from(after != base);
                base = after;
                let loaded = Index::load(&path);
                assert_eq!(loaded.generation, turn);
                assert!(loaded.records.len() <= 64 + 64 / DRIFT);
            }
            // A journal of eight records, then a fold on the ninth.
            assert_eq!(rewrites, 640 / (64 / DRIFT + 1));
            assert!(publisher.fold(now()));
            assert_eq!(Index::load(&path).records.len(), 64);
        }

        /// What `fold` prunes for. Each run loads the files' lazier view; if
        /// it wrote that back unpruned, a publisher restarted before its
        /// journal filled would grow the base by a journal every time.
        #[test]
        fn restarting_never_writes_back_more_than_the_limits_allow() {
            let path = fresh("restarts");
            for _ in 0..40 {
                let mut publisher = started(&path, up_to(16));
                push(&mut publisher, "a", 2);
            }
            assert_eq!(Index::load(&path).generation, 80);
            assert!(Index::load(&path).records.len() <= 16 + 2);
        }

        /// A journal can add records and nothing else. A turn that is past
        /// keeping when it arrives moves the floor without leaving a record,
        /// and readers have to see that floor or they wait for nothing.
        #[test]
        fn a_record_discarded_as_it_arrives_still_moves_the_published_floor() {
            let path = fresh("expired-on-arrival");
            let mut publisher = started(
                &path,
                Limits {
                    max_age_secs: 20,
                    ..unbounded()
                },
            );
            let mut reader = Reader::new(&path);
            assert_eq!(reader.refresh().first_after("a", 0), Lookup::Pending);
            assert!(publisher.push_events(&[completion("a", 10)], at(31)));
            assert!(publisher.publish(at(31)));
            assert_eq!(
                reader.refresh().first_after("a", 0),
                Lookup::Expired { floor: 2 }
            );
        }

        /// Random histories of an observer publishing, folding, restarting
        /// and being replaced for a while by a build without journals, with
        /// one waiter's reader open throughout and polling only now and then.
        ///
        /// After every step, a fresh load holds exactly what has been
        /// published: its generation is the publisher's, and its records run
        /// without a gap from its floor to that generation, within the limit
        /// and the journal's allowance. Whenever the reader polls it agrees
        /// with a fresh load. And while one line of publishers runs, a
        /// reader never sees a generation lower than one it has already
        /// seen, which is what `wait` takes its watermark on trust of.
        mod property {
            use super::*;
            use proptest::prelude::*;

            #[derive(Clone, Debug)]
            enum Op {
                Push(u64),
                Fold,
                Restart,
                Legacy(u64),
                Poll,
            }

            fn op() -> impl Strategy<Value = Op> {
                prop_oneof![
                    6 => (1u64..=3).prop_map(Op::Push),
                    1 => Just(Op::Fold),
                    1 => Just(Op::Restart),
                    1 => (1u64..=3).prop_map(Op::Legacy),
                    3 => Just(Op::Poll),
                ]
            }

            #[derive(Default)]
            struct Seen {
                appended: AtomicUsize,
                folded_when_full: AtomicUsize,
                followed_an_append: AtomicUsize,
                reread_after_a_fold: AtomicUsize,
                legacy: AtomicUsize,
                pruned: AtomicUsize,
            }

            fn run(max_records: usize, ops: &[Op], seen: &Seen) -> Result<(), TestCaseError> {
                let limits = up_to(max_records);
                let allowance = (max_records / DRIFT).max(1) + 3;
                let path = fresh("property");
                let mut publisher = started(&path, limits);
                let mut reader = Reader::new(&path);
                let mut published = 0u64;
                let mut last_seen = 0u64;
                let mut base_at_poll = Stamp::of(&path);
                for op in ops {
                    let base = Stamp::of(&path);
                    match op {
                        Op::Push(count) => {
                            push(&mut publisher, "a", *count);
                            published += count;
                            if Stamp::of(&path) == base {
                                seen.appended.fetch_add(1, Relaxed);
                            } else {
                                seen.folded_when_full.fetch_add(1, Relaxed);
                            }
                        }
                        Op::Fold => prop_assert!(publisher.fold(now())),
                        Op::Restart => publisher = started(&path, limits),
                        Op::Legacy(count) => {
                            // It reads the base alone, publishes by rewriting
                            // it, and then this build takes over again.
                            let text = std::fs::read_to_string(&path).unwrap();
                            let mut old = Index::decode(&text);
                            old.limits = limits;
                            let events: Vec<Event> =
                                (0..*count).map(|n| completion("a", n)).collect();
                            old.push_events(&events, now());
                            prop_assert!(old.write_atomic(&path));
                            published = old.generation;
                            // Generations start over from the base; a reader
                            // cannot be asked not to notice.
                            last_seen = 0;
                            publisher = started(&path, limits);
                            seen.legacy.fetch_add(1, Relaxed);
                        }
                        Op::Poll => {
                            let before = reader.view.as_ref().map(|view| view.offset);
                            let folded = Stamp::of(&path) != base_at_poll;
                            let view = reader.refresh().clone();
                            let after = reader.view.as_ref().map(|view| view.offset);
                            prop_assert_eq!(view.generation, published);
                            prop_assert_eq!(generations(&view), generations(&Index::load(&path)));
                            prop_assert_eq!(view.floor, Index::load(&path).floor);
                            prop_assert!(view.generation >= last_seen);
                            last_seen = view.generation;
                            if folded {
                                seen.reread_after_a_fold.fetch_add(1, Relaxed);
                            } else if after > before {
                                seen.followed_an_append.fetch_add(1, Relaxed);
                            }
                            base_at_poll = Stamp::of(&path);
                        }
                    }
                    let loaded = Index::load(&path);
                    let held = generations(&loaded);
                    prop_assert_eq!(loaded.generation, published);
                    prop_assert!(held.windows(2).all(|pair| pair[1] == pair[0] + 1));
                    if let (Some(first), Some(last)) = (held.first(), held.last()) {
                        prop_assert_eq!(*first, loaded.floor);
                        prop_assert_eq!(*last, published);
                    } else {
                        prop_assert_eq!(loaded.floor, published + 1);
                    }
                    prop_assert!(held.len() <= max_records + allowance);
                    if loaded.floor > 1 {
                        seen.pruned.fetch_add(1, Relaxed);
                    }
                }
                let _ = std::fs::remove_dir_all(path.parent().unwrap());
                Ok(())
            }

            #[test]
            fn a_reader_holds_exactly_what_has_been_published() {
                let seen = Seen::default();
                let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
                    cases: 192,
                    ..ProptestConfig::default()
                });
                let strategy = (1usize..40, prop::collection::vec(op(), 1..60));
                runner
                    .run(&strategy, |(max_records, ops)| {
                        run(max_records, &ops, &seen)
                    })
                    .unwrap();
                let counts = [
                    ("a push appended to the journal", &seen.appended),
                    ("a push folded a full journal", &seen.folded_when_full),
                    (
                        "a poll read only what was appended",
                        &seen.followed_an_append,
                    ),
                    ("a poll reread after a fold", &seen.reread_after_a_fold),
                    ("a build without journals took over", &seen.legacy),
                    ("history was pruned", &seen.pruned),
                ];
                for (what, count) in counts {
                    assert!(count.load(Relaxed) > 0, "generator never reached: {what}");
                }
            }
        }
    }
}
