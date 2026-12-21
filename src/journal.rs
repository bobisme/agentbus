//! State kept as a base file plus an append-only journal of what changed.
//!
//! The files this serves are each one JSON document — every transcript's
//! cursor, every retained completion — and each used to be rewritten whole
//! whenever one record in it changed. One transcript growing by a line cost
//! two megabytes; one turn ending cost six. Measured on a machine with two
//! agents working: 48 MB written in ninety seconds, of which 10 KB was news,
//! and 217 GB over two days.
//!
//! So a change is appended to a journal beside the base, and the base is
//! rewritten — folded — only once the journal has grown enough to be worth
//! it. Writing then costs in proportion to what changed rather than to what
//! is known.
//!
//! Two rules keep the pair honest, and every user of this module follows them:
//!
//!   - A journal names the base it extends. A fold writes the new base under
//!     a fresh token, then starts a journal carrying the same one. A journal
//!     whose token is not its base's is ignored whole: it is left over from a
//!     fold that was interrupted, or from a base since rewritten by a build
//!     that knows nothing about journals, and either way the base already
//!     holds everything it had to say.
//!
//!   - A journal is only ever appended to. Starting again means a new file
//!     renamed over the old one, never a truncation, so a reader holding an
//!     offset can tell from the file's identity whether that offset still
//!     means anything.

use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// How far past a bound a file may drift before it is rewritten back to it:
/// one part in this many.
///
/// Holding a bound exactly means rewriting the file for every record that
/// arrives once it is full — to drop one old line, write ten thousand. With
/// slack, the same rewrite happens once per eighth of the file instead.
pub const DRIFT: usize = 8;

/// The journal that goes with a base file: the same name, as `.journal`.
pub fn path_for(base: &Path) -> PathBuf {
    base.with_extension("journal")
}

/// A name for one fold, never used for another.
pub fn token() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{:x}-{:x}-{:x}",
        now.as_nanos(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

/// The token a journal's first line gives, if it is a header at all.
pub fn extends(first_line: &str) -> Option<String> {
    serde_json::from_str::<Value>(first_line)
        .ok()?
        .get("extends")?
        .as_str()
        .map(str::to_string)
}

/// Replace `path` with `text` by rename, so no reader sees half of it.
///
/// `durable` waits for the bytes to reach the disk before the rename. A fold
/// asks for that: the journal the new base supersedes is about to be
/// discarded, and until the base is really there the journal is the only
/// copy of what it holds.
pub fn replace(path: &Path, text: &str, durable: bool) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    let tmp = PathBuf::from(name);
    let write = || -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        if durable {
            file.sync_data()?;
        }
        Ok(())
    };
    write().is_ok() && std::fs::rename(&tmp, path).is_ok()
}

/// Begin a journal for the base just written under `token`.
pub fn start(path: &Path, token: &str) -> bool {
    replace(path, &format!("{}\n", json!({ "extends": token })), false)
}

/// Append whole lines in one write, and say how many bytes that was.
///
/// Never creates the file. A journal exists because a fold started it, with
/// its header; one that has gone missing is a reason to fold again, not to
/// begin a headerless file that no reader would believe.
pub fn append(path: &Path, lines: &[String]) -> Option<u64> {
    let mut text = String::with_capacity(lines.iter().map(|line| line.len() + 1).sum());
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    let mut file = std::fs::OpenOptions::new().append(true).open(path).ok()?;
    file.write_all(text.as_bytes()).ok()?;
    Some(text.len() as u64)
}

/// What a file was when it was looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
}

impl Stamp {
    fn from(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        }
    }

    pub fn of(path: &Path) -> Option<Self> {
        std::fs::metadata(path).ok().map(|meta| Self::from(&meta))
    }

    /// Of an open file, so the stamp is of exactly the bytes then read.
    pub fn of_file(file: &File) -> Option<Self> {
        file.metadata().ok().map(|meta| Self::from(&meta))
    }

    /// Whether both are the same file, however much it has grown since.
    pub fn same_file(&self, other: &Self) -> bool {
        (self.dev, self.ino) == (other.dev, other.ino)
    }
}

/// Open a journal for reading, with what it is right now.
pub fn open(path: &Path) -> Option<(File, Stamp)> {
    let file = File::open(path).ok()?;
    let stamp = Stamp::of_file(&file)?;
    Some((file, stamp))
}

/// The complete lines from `offset` on, and the offset just past them.
///
/// A line still being written has no newline yet. It is left where it is and
/// read whole on a later call, rather than handed over as half a record.
pub fn read_from(file: &mut File, offset: u64) -> (Vec<String>, u64) {
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(offset)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return (Vec::new(), offset);
    }
    let end = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    let lines = bytes[..end]
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect();
    (lines, offset + end as u64)
}

/// Every complete line of the journal at `path`; none if there is no journal.
pub fn read(path: &Path) -> Vec<String> {
    open(path)
        .map(|(mut file, _)| read_from(&mut file, 0).0)
        .unwrap_or_default()
}

/// One reader's place in a file that is appended to, or replaced whole, and
/// never rewritten where it lies.
///
/// Whoever keeps something derived from such a file — the newest registration
/// for each session, how many records an inbox holds — used to read all of it
/// again to learn what the last line appended had changed. A follower hands
/// over the lines added since it last looked, and says when what it hands
/// over is instead the file from its beginning, because it is not the file
/// that was being followed or is shorter than was read of it.
///
/// A file put in the place of the one followed is told apart by being a
/// different file, or a shorter one. One that is neither goes unnoticed, so
/// whoever replaces a file it is itself following starts a new follower.
#[derive(Default)]
pub struct Follower {
    /// The file last read, and how far into it.
    at: Option<(Stamp, u64)>,
}

/// What a [`Follower`] read.
pub struct Polled {
    /// Whether `lines` is everything in the file, so that whatever was built
    /// from earlier lines is to be discarded first. Also when there is no
    /// file, and so no lines.
    pub fresh: bool,
    pub lines: Vec<String>,
}

impl Follower {
    pub fn poll(&mut self, path: &Path) -> Polled {
        // Nearly always nothing has been added, and one stat says so.
        if let (Some(now), Some((then, offset))) = (Stamp::of(path), &self.at) {
            if now.same_file(then) && now.len == *offset {
                return Polled {
                    fresh: false,
                    lines: Vec::new(),
                };
            }
        }
        let Some((mut file, stamp)) = open(path) else {
            self.at = None;
            return Polled {
                fresh: true,
                lines: Vec::new(),
            };
        };
        let from = match &self.at {
            Some((then, offset)) if stamp.same_file(then) && stamp.len >= *offset => *offset,
            _ => 0,
        };
        let (lines, offset) = read_from(&mut file, from);
        self.at = Some((stamp, offset));
        Polled {
            fresh: from == 0,
            lines,
        }
    }

    /// How many bytes of the file have been read: all of it, short of a line
    /// still being written.
    pub fn offset(&self) -> u64 {
        self.at.as_ref().map_or(0, |(_, offset)| *offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agentbus-journal-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_started_journal_names_its_base_and_takes_appends() {
        let path = dir("start").join("state.journal");
        assert!(start(&path, "t1"));
        assert_eq!(
            append(&path, &["{\"a\":1}".into(), "{\"a\":2}".into()]),
            Some(16)
        );
        let lines = read(&path);
        assert_eq!(extends(&lines[0]).as_deref(), Some("t1"));
        assert_eq!(&lines[1..], ["{\"a\":1}", "{\"a\":2}"]);
    }

    #[test]
    fn appending_never_creates_a_headerless_journal() {
        let path = dir("missing").join("state.journal");
        assert_eq!(append(&path, &["{}".into()]), None);
        assert!(!path.exists());
        assert!(read(&path).is_empty());
    }

    #[test]
    fn a_line_still_being_written_is_left_for_the_next_read() {
        let path = dir("torn").join("state.journal");
        std::fs::write(&path, "one\ntw").unwrap();
        let (mut file, _) = open(&path).unwrap();
        let (lines, offset) = read_from(&mut file, 0);
        assert_eq!((lines, offset), (vec!["one".to_string()], 4));

        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writer.write_all(b"o\nthree\n").unwrap();
        let (lines, offset) = read_from(&mut file, offset);
        assert_eq!(lines, ["two", "three"]);
        assert_eq!(offset, 14);
        // Nothing new is nothing, and the offset stays put.
        assert_eq!(read_from(&mut file, offset), (Vec::new(), 14));
    }

    #[test]
    fn starting_again_is_a_different_file_and_growing_is_the_same_one() {
        let path = dir("identity").join("state.journal");
        assert!(start(&path, "t1"));
        let first = Stamp::of(&path).unwrap();
        append(&path, &["{}".into()]).unwrap();
        let grown = Stamp::of(&path).unwrap();
        assert!(grown.same_file(&first));
        assert_ne!(grown, first);

        // The old file is held open, as a reader mid-poll would hold it, so
        // its inode cannot be handed straight to the replacement.
        let _held = File::open(&path).unwrap();
        assert!(start(&path, "t2"));
        assert!(!Stamp::of(&path).unwrap().same_file(&first));
    }

    fn add(path: &Path, text: &str) {
        let mut writer = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_follower_hands_over_only_what_was_added() {
        let path = dir("follow").join("register.jsonl");
        let mut follower = Follower::default();
        add(&path, "one\ntwo\n");
        let first = follower.poll(&path);
        assert!(first.fresh);
        assert_eq!(first.lines, ["one", "two"]);
        assert_eq!(follower.offset(), 8);

        let idle = follower.poll(&path);
        assert!(!idle.fresh);
        assert!(idle.lines.is_empty());

        add(&path, "three\nfo");
        let next = follower.poll(&path);
        assert!(!next.fresh);
        assert_eq!(next.lines, ["three"]);
        // The line still being written is not counted as read.
        assert_eq!(follower.offset(), 14);
        add(&path, "ur\n");
        let last = follower.poll(&path);
        assert!(!last.fresh);
        assert_eq!(last.lines, ["four"]);
        assert_eq!(follower.offset(), 19);
    }

    #[test]
    fn a_follower_starts_over_on_a_file_that_is_not_the_one_it_was_reading() {
        let dir = dir("follow-replaced");
        let path = dir.join("register.jsonl");
        let mut follower = Follower::default();
        add(&path, "one\ntwo\nthree\n");
        follower.poll(&path);

        // Replaced by rename with something longer, as a compaction is not
        // but as nothing forbids. The old file is held open, so that its
        // inode cannot be handed straight to the replacement.
        let _held = File::open(&path).unwrap();
        let tmp = dir.join("register.jsonl.tmp");
        std::fs::write(&tmp, "a\nb\nc\nd\ne\nf\ng\nh\n").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let replaced = follower.poll(&path);
        assert!(replaced.fresh);
        assert_eq!(replaced.lines.len(), 8);

        // Cut short where it lies: the same file, with less in it than was read.
        std::fs::write(&path, "z\n").unwrap();
        let shorter = follower.poll(&path);
        assert!(shorter.fresh);
        assert_eq!(shorter.lines, ["z"]);
    }

    #[test]
    fn a_follower_of_no_file_holds_nothing_and_picks_one_up_when_it_appears() {
        let path = dir("follow-missing").join("register.jsonl");
        let mut follower = Follower::default();
        let none = follower.poll(&path);
        assert!(none.fresh);
        assert!(none.lines.is_empty());
        assert_eq!(follower.offset(), 0);

        add(&path, "one\n");
        let found = follower.poll(&path);
        assert!(found.fresh);
        assert_eq!(found.lines, ["one"]);

        std::fs::remove_file(&path).unwrap();
        let gone = follower.poll(&path);
        assert!(gone.fresh);
        assert!(gone.lines.is_empty());
        assert_eq!(follower.offset(), 0);
    }

    #[test]
    fn tokens_do_not_repeat() {
        assert_ne!(token(), token());
    }

    #[test]
    fn a_line_that_is_not_a_header_names_no_base() {
        assert_eq!(extends("{\"generation\":4}"), None);
        assert_eq!(extends("not json"), None);
        assert_eq!(extends(""), None);
    }
}
