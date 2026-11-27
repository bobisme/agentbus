//! Restart-safe transcript publication cursors.
//!
//! The observer still replays active history to reconstruct the snapshot after
//! a restart, but these cursors say which bytes have already been eligible for
//! publication. A transcript rediscovered later is primed through its saved
//! prefix only to rebuild source-specific parser state; that prefix is never
//! emitted as news.
//!
//! There is a cursor for every transcript that exists, not just the live
//! ones: a session resumed after a month has to be told apart from its own
//! history. That is thousands of cursors of which a handful move, so they are
//! kept as a base and a journal (see `journal`), and a pass in which three
//! transcripts grew writes three lines.

use crate::journal;
use crate::tail::TailCheckpoint;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Version 2 stores the partial line as lowercase hex in `partial_hex`, because
/// a partial line is raw bytes and may end inside a multibyte character, which
/// a JSON string cannot hold. Version 1 stored it lossily as a string in
/// `partial`; those files still load, their string becoming its UTF-8 bytes.
const VERSION: u64 = 2;
const OLDEST_READABLE: u64 = 1;

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 15) as usize] as char);
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let raw = text.as_bytes();
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    raw.chunks(2)
        .map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?))
        .collect()
}
pub const MAX_ENTRIES: usize = 10_000;

/// A journal smaller than this is not worth folding, however small the base.
const MIN_FOLD_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedCursor {
    pub dev: u64,
    pub ino: u64,
    pub modified_ns: u128,
    pub tail: TailCheckpoint,
}

impl SavedCursor {
    pub fn capture(path: &Path, tail: TailCheckpoint) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            modified_ns,
            tail,
        })
    }

    pub fn matches(&self, path: &Path) -> bool {
        std::fs::metadata(path)
            .map(|meta| {
                meta.dev() == self.dev && meta.ino() == self.ino && meta.len() >= self.tail.offset
            })
            .unwrap_or(false)
    }
}

/// One cursor as it is written, in the base's list and as a journal line.
fn entry(path: &Path, saved: &SavedCursor) -> Value {
    json!({
        "path": path.to_string_lossy(),
        "dev": saved.dev,
        "ino": saved.ino,
        "modified_ns": saved.modified_ns.to_string(),
        "offset": saved.tail.offset,
        "partial_hex": hex_encode(&saved.tail.partial),
    })
}

fn entry_from(entry: &Value, version: u64) -> Option<(PathBuf, SavedCursor)> {
    let path = PathBuf::from(entry.get("path")?.as_str()?);
    let dev = entry.get("dev")?.as_u64()?;
    let ino = entry.get("ino")?.as_u64()?;
    let modified_ns = entry
        .get("modified_ns")
        .and_then(Value::as_str)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let offset = entry.get("offset")?.as_u64()?;
    // An undecodable partial drops the entry: resuming with the wrong
    // bytes would emit a corrupt line, while a dropped cursor is
    // re-seeded at the file's end by the caller.
    let partial = if version == 1 {
        entry
            .get("partial")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .as_bytes()
            .to_vec()
    } else {
        match entry.get("partial_hex").and_then(Value::as_str) {
            Some(hex) => hex_decode(hex)?,
            None => Vec::new(),
        }
    };
    Some((
        path,
        SavedCursor {
            dev,
            ino,
            modified_ns,
            tail: TailCheckpoint { offset, partial },
        },
    ))
}

/// A base file's cursors, and the token of the journal that extends it. A
/// base written before journals existed, or by a build without them, has none.
fn decode(text: &str) -> Option<(BTreeMap<PathBuf, SavedCursor>, Option<String>)> {
    let root = serde_json::from_str::<Value>(text).ok()?;
    let version = match root.get("version").and_then(Value::as_u64) {
        Some(v) if (OLDEST_READABLE..=VERSION).contains(&v) => v,
        _ => return None,
    };
    let entries = root.get("streams").and_then(Value::as_array)?;
    let token = root
        .get("journal")
        .and_then(Value::as_str)
        .map(str::to_string);
    let cursors = entries
        .iter()
        .filter_map(|entry| entry_from(entry, version))
        .collect();
    Some((cursors, token))
}

fn read_base(path: &Path) -> (BTreeMap<PathBuf, SavedCursor>, Option<String>) {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| decode(&text))
        .unwrap_or_default()
}

/// The base file alone, as a build without journals wrote and read it.
#[cfg(test)]
pub fn load(path: &Path) -> BTreeMap<PathBuf, SavedCursor> {
    read_base(path).0
}

/// Keep only existing, most-recently-modified transcripts.
fn prune(cursors: &mut BTreeMap<PathBuf, SavedCursor>) {
    cursors.retain(|path, saved| saved.matches(path));
    if cursors.len() <= MAX_ENTRIES {
        return;
    }
    let mut oldest: Vec<(PathBuf, u128)> = cursors
        .iter()
        .map(|(path, saved)| (path.clone(), saved.modified_ns))
        .collect();
    oldest.sort_by_key(|(_, modified)| *modified);
    let remove = oldest.len() - MAX_ENTRIES;
    for (path, _) in oldest.into_iter().take(remove) {
        cursors.remove(&path);
    }
}

fn encode_base(cursors: &BTreeMap<PathBuf, SavedCursor>, token: Option<&str>) -> String {
    let streams: Vec<Value> = cursors
        .iter()
        .map(|(path, saved)| entry(path, saved))
        .collect();
    let mut root = json!({ "version": VERSION, "streams": streams });
    if let Some(token) = token {
        root["journal"] = json!(token);
    }
    serde_json::to_string(&root).unwrap_or_default()
}

/// The base file alone, as a build without journals wrote it.
#[cfg(test)]
pub fn encode(cursors: &BTreeMap<PathBuf, SavedCursor>) -> String {
    encode_base(cursors, None)
}

/// Every cursor, in memory and on disk.
///
/// Nothing here writes unless asked to: an observer that is not the publisher
/// opens the same files to learn where publication stands, and must leave
/// them exactly as it found them.
pub struct Store {
    base: PathBuf,
    journal: PathBuf,
    cursors: BTreeMap<PathBuf, SavedCursor>,
    /// Recorded, and not yet on disk in either file.
    unsaved: BTreeSet<PathBuf>,
    /// Whether the journal on disk extends the base on disk. Until a fold
    /// here has made that so, nothing may be appended: a line added to a
    /// journal no base vouches for is a line no reader will ever apply.
    journal_live: bool,
    journal_bytes: u64,
    base_bytes: u64,
}

impl Store {
    pub fn open(path: &Path) -> Self {
        let journal = journal::path_for(path);
        let (mut cursors, token) = read_base(path);
        let lines = journal::read(&journal);
        let extends_base =
            token.is_some() && lines.first().and_then(|line| journal::extends(line)) == token;
        if extends_base {
            // In order, so the last word on a transcript is the one kept. A
            // line that does not parse is skipped rather than ending the
            // replay: each stands alone, and the ones after it are still true.
            for line in &lines[1..] {
                let saved = serde_json::from_str::<Value>(line)
                    .ok()
                    .and_then(|value| entry_from(&value, VERSION));
                if let Some((transcript, saved)) = saved {
                    cursors.insert(transcript, saved);
                }
            }
        }
        Self {
            base: path.to_path_buf(),
            journal,
            cursors,
            unsaved: BTreeSet::new(),
            journal_live: false,
            journal_bytes: 0,
            base_bytes: 0,
        }
    }

    pub fn get(&self, path: &Path) -> Option<&SavedCursor> {
        self.cursors.get(path)
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.cursors.contains_key(path)
    }

    /// Note where a transcript stands. Costs nothing if it has not moved.
    pub fn record(&mut self, path: PathBuf, saved: SavedCursor) {
        if self.cursors.get(&path) == Some(&saved) {
            return;
        }
        self.unsaved.insert(path.clone());
        self.cursors.insert(path, saved);
    }

    /// Put on disk whatever was recorded since the last save.
    ///
    /// Normally that is an append of the cursors that moved. The whole base
    /// is rewritten only once the journal has grown as large as it, which
    /// bounds both files and keeps the bytes written within a small multiple
    /// of the bytes that changed.
    pub fn save(&mut self) -> bool {
        if self.unsaved.is_empty() {
            return true;
        }
        if self.journal_live && self.journal_bytes < self.base_bytes.max(MIN_FOLD_BYTES) {
            let lines: Vec<String> = self
                .unsaved
                .iter()
                .filter_map(|path| Some(entry(path, self.cursors.get(path)?).to_string()))
                .collect();
            if let Some(bytes) = journal::append(&self.journal, &lines) {
                self.journal_bytes += bytes;
                self.unsaved.clear();
                return true;
            }
            // How much of a failed append landed is unknowable, so nothing
            // more goes after it. The fold below does not need the journal.
            self.journal_live = false;
        }
        self.fold()
    }

    /// Rewrite the base from memory and start the journal again.
    ///
    /// The only place the table is pruned. Checking every cursor against its
    /// file is a stat per transcript ever seen, which is affordable here and
    /// was not when it ran on every pass; a cursor for a file that has gone
    /// is never trusted in the meantime, because whoever looks one up checks
    /// `matches` first.
    pub fn fold(&mut self) -> bool {
        prune(&mut self.cursors);
        let token = journal::token();
        let text = encode_base(&self.cursors, Some(&token));
        if !journal::replace(&self.base, &text, true) {
            return false;
        }
        // The base holds everything now, whatever becomes of the journal.
        self.unsaved.clear();
        self.base_bytes = text.len() as u64;
        self.journal_bytes = 0;
        self.journal_live = journal::start(&self.journal, &token);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_or_newer_checkpoint_is_ignored() {
        let dir = std::env::temp_dir().join(format!("agentbus-cursor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cursors.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_empty());
        std::fs::write(&path, r#"{"version":999,"streams":[]}"#).unwrap();
        assert!(load(&path).is_empty());
    }

    #[test]
    fn checkpoint_round_trips_large_timestamps_without_json_precision_loss() {
        let path = PathBuf::from("/tmp/transcript.jsonl");
        let mut input = BTreeMap::new();
        input.insert(
            path.clone(),
            SavedCursor {
                dev: 2,
                ino: 3,
                modified_ns: u64::MAX as u128 + 99,
                tail: TailCheckpoint {
                    offset: 44,
                    partial: b"half".to_vec(),
                },
            },
        );
        let root: Value = serde_json::from_str(&encode(&input)).unwrap();
        let dir = std::env::temp_dir().join(format!("agentbus-cursor-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let saved = dir.join("cursors.json");
        std::fs::write(&saved, serde_json::to_string(&root).unwrap()).unwrap();
        let got = load(&saved);
        assert_eq!(got[&path].modified_ns, u64::MAX as u128 + 99);
        assert_eq!(got[&path].tail.partial, b"half");
    }

    #[test]
    fn truncation_invalidates_a_saved_cursor() {
        let dir =
            std::env::temp_dir().join(format!("agentbus-cursor-truncate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        std::fs::write(&path, "long history\n").unwrap();
        let saved = SavedCursor::capture(
            &path,
            TailCheckpoint {
                offset: 13,
                partial: Vec::new(),
            },
        )
        .unwrap();
        std::fs::write(&path, "new\n").unwrap();
        assert!(!saved.matches(&path));
    }

    #[test]
    fn a_version_1_file_still_loads() {
        let dir = std::env::temp_dir().join(format!("agentbus-cursor-v1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let saved = dir.join("cursors.json");
        std::fs::write(
            &saved,
            r#"{"version":1,"streams":[{"path":"/tmp/t.jsonl","dev":2,"ino":3,
                "modified_ns":"77","offset":44,"partial":"h\u00e9"}]}"#,
        )
        .unwrap();
        let got = load(&saved);
        let cursor = &got[&PathBuf::from("/tmp/t.jsonl")];
        assert_eq!(cursor.tail.offset, 44);
        assert_eq!(cursor.tail.partial, "h\u{e9}".as_bytes());
        assert_eq!(cursor.modified_ns, 77);
    }

    #[test]
    fn a_partial_ending_inside_a_character_round_trips() {
        let path = PathBuf::from("/tmp/transcript.jsonl");
        let mut input = BTreeMap::new();
        let partial = vec![b'x', 0xc3, 0xff, 0x00];
        input.insert(
            path.clone(),
            SavedCursor {
                dev: 1,
                ino: 1,
                modified_ns: 0,
                tail: TailCheckpoint {
                    offset: 4,
                    partial: partial.clone(),
                },
            },
        );
        let dir = std::env::temp_dir().join(format!("agentbus-cursor-hex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let saved = dir.join("cursors.json");
        std::fs::write(&saved, encode(&input)).unwrap();
        assert_eq!(load(&saved)[&path].tail.partial, partial);
    }

    fn store_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentbus-cursor-store-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A transcript on disk, long enough for any offset used here.
    fn transcript(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "x".repeat(64)).unwrap();
        path
    }

    fn at(path: &Path, offset: u64, partial: &[u8]) -> SavedCursor {
        SavedCursor::capture(
            path,
            TailCheckpoint {
                offset,
                partial: partial.to_vec(),
            },
        )
        .unwrap()
    }

    fn offset_of(file: &Path, transcript: &Path) -> Option<u64> {
        Store::open(file)
            .get(transcript)
            .map(|saved| saved.tail.offset)
    }

    #[test]
    fn a_moved_cursor_is_appended_and_the_base_left_alone() {
        let dir = store_dir("append");
        let file = dir.join("cursors.json");
        let (a, b) = (transcript(&dir, "a.jsonl"), transcript(&dir, "b.jsonl"));
        let mut store = Store::open(&file);
        store.record(a.clone(), at(&a, 3, b""));
        store.record(b.clone(), at(&b, 5, b""));
        assert!(store.fold());
        let base = journal::Stamp::of(&file);

        let moved = at(&a, 9, b"ha\xc3");
        store.record(a.clone(), moved.clone());
        assert!(store.save());
        assert_eq!(journal::Stamp::of(&file), base, "the base was rewritten");
        // One line for the cursor that moved, after the header; none for b.
        assert_eq!(journal::read(&journal::path_for(&file)).len(), 2);

        let reopened = Store::open(&file);
        assert_eq!(reopened.get(&a), Some(&moved));
        assert_eq!(reopened.get(&b).map(|saved| saved.tail.offset), Some(5));
        // The base alone, as a build without journals reads it, is behind.
        assert_eq!(load(&file)[&a].tail.offset, 3);
    }

    #[test]
    fn a_cursor_that_has_not_moved_writes_nothing() {
        let dir = store_dir("unmoved");
        let file = dir.join("cursors.json");
        let a = transcript(&dir, "a.jsonl");
        let mut store = Store::open(&file);
        store.record(a.clone(), at(&a, 3, b""));
        assert!(store.fold());
        let before = (
            journal::Stamp::of(&file),
            journal::Stamp::of(&journal::path_for(&file)),
        );
        store.record(a.clone(), at(&a, 3, b""));
        assert!(store.save());
        let after = (
            journal::Stamp::of(&file),
            journal::Stamp::of(&journal::path_for(&file)),
        );
        assert_eq!(after, before);
    }

    /// An observer that is not the publisher opens the cursors to read them.
    #[test]
    fn opening_and_recording_touch_nothing_until_asked_to_save() {
        let dir = store_dir("read-only");
        let file = dir.join("cursors.json");
        let a = transcript(&dir, "a.jsonl");
        let mut store = Store::open(&file);
        store.record(a.clone(), at(&a, 3, b""));
        assert!(store.contains(&a));
        assert!(!file.exists());
        assert!(!journal::path_for(&file).exists());
    }

    /// A build without journals ran as the observer for a while. Its base is
    /// the newer word; the journal beside it is from before, and applying it
    /// would move cursors backwards and publish their transcripts twice.
    #[test]
    fn a_journal_is_ignored_once_its_base_was_rewritten_without_it() {
        let dir = store_dir("legacy-takeover");
        let file = dir.join("cursors.json");
        let a = transcript(&dir, "a.jsonl");
        let mut store = Store::open(&file);
        store.record(a.clone(), at(&a, 3, b""));
        assert!(store.fold());
        store.record(a.clone(), at(&a, 9, b""));
        assert!(store.save());
        assert_eq!(offset_of(&file, &a), Some(9));

        let mut newer = BTreeMap::new();
        newer.insert(a.clone(), at(&a, 12, b""));
        std::fs::write(&file, encode(&newer)).unwrap();
        assert_eq!(offset_of(&file, &a), Some(12));
    }

    #[test]
    fn a_fold_stopped_before_its_journal_started_keeps_the_new_base() {
        let dir = store_dir("interrupted");
        let file = dir.join("cursors.json");
        let journal = journal::path_for(&file);
        let a = transcript(&dir, "a.jsonl");
        let mut store = Store::open(&file);
        store.record(a.clone(), at(&a, 3, b""));
        assert!(store.fold());
        store.record(a.clone(), at(&a, 9, b""));
        assert!(store.save());
        let absorbed = std::fs::read(&journal).unwrap();

        store.record(a.clone(), at(&a, 12, b""));
        assert!(store.fold());
        std::fs::write(&journal, &absorbed).unwrap();
        assert_eq!(offset_of(&file, &a), Some(12));
    }

    #[test]
    fn a_line_cut_short_by_a_crash_costs_only_that_line() {
        let dir = store_dir("torn");
        let file = dir.join("cursors.json");
        let journal = journal::path_for(&file);
        let a = transcript(&dir, "a.jsonl");
        let mut store = Store::open(&file);
        store.record(a.clone(), at(&a, 3, b""));
        assert!(store.fold());
        store.record(a.clone(), at(&a, 9, b""));
        assert!(store.save());
        store.record(a.clone(), at(&a, 12, b""));
        assert!(store.save());
        let whole = std::fs::read(&journal).unwrap();
        std::fs::write(&journal, &whole[..whole.len() - 10]).unwrap();
        assert_eq!(offset_of(&file, &a), Some(9));
    }

    #[test]
    fn the_journal_is_folded_once_it_outgrows_the_base() {
        let dir = store_dir("fold");
        let file = dir.join("cursors.json");
        let journal = journal::path_for(&file);
        let (a, gone) = (transcript(&dir, "a.jsonl"), transcript(&dir, "gone.jsonl"));
        let mut store = Store::open(&file);
        store.record(a.clone(), at(&a, 0, b""));
        store.record(gone.clone(), at(&gone, 1, b""));
        assert!(store.fold());
        std::fs::remove_file(&gone).unwrap();

        // A long unfinished line makes each change about 8 KiB on disk.
        let partial = vec![b'p'; 4096];
        let base = journal::Stamp::of(&file);
        let mut appended = 0;
        for offset in 1..=64u64 {
            store.record(a.clone(), at(&a, offset, &partial));
            assert!(store.save());
            if journal::Stamp::of(&file) != base {
                break;
            }
            appended += 1;
            assert_eq!(offset_of(&file, &a), Some(offset));
        }
        // Appended until the journal passed the smallest size worth folding.
        let per_line = std::fs::metadata(&journal).unwrap().len();
        assert!(appended > 1 && appended < 64, "appended {appended} times");
        assert!(per_line < 8192, "the journal was not started again");
        assert_eq!(offset_of(&file, &a), Some(appended + 1));
        // The fold is where a cursor for a file that has gone is dropped.
        assert_eq!(offset_of(&file, &gone), None);
        assert!(load(&file).contains_key(&a));
    }
}
