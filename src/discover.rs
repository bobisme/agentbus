//! Find the transcripts worth following.
//!
//! A machine that has been used for a while holds thousands of transcripts,
//! and a handful are alive at any moment. So recency filtering is load-bearing
//! rather than an optimisation: tailing them all would open a file handle per
//! historical session.
//!
//! Finding the recent ones is itself the cost, though, when the question is
//! put afresh on every pass. Measured here: four hundred directories read and
//! nine thousand transcripts stat'd, three times a second, to learn that the
//! same twenty were live. A [`Scanner`] therefore remembers what it saw and
//! asks again only where the answer can have changed:
//!
//!   - A directory is read again when its modification time moves, which is
//!     what creating or removing an entry does to it.
//!   - A transcript modified within the last day is stat'd on every pass. An
//!     older one is cold, and is stat'd once every few seconds.
//!
//! Everything this skips is looked at within [`COLD_EVERY`] regardless, so
//! that is the most a change can go unseen: a session resumed after more than
//! a day of silence appears a few seconds late. A new session does not, and
//! nor does a resumed one whose agent registers it: see [`Scanner::wake`].

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Claude,
    Codex,
    Agy,
    Pi,
}

pub struct Found {
    pub path: PathBuf,
    pub source: Source,
    /// Set for Claude subagent transcripts, which live in a `subagents/` dir
    /// beside the parent and are named `agent-<id>.jsonl`.
    pub parent_session: Option<String>,
}

/// What one pass found.
pub struct Pass {
    /// Every transcript touched within the window asked about.
    pub active: Vec<Found>,
    /// Transcripts that were there and are not any more. Each is reported
    /// once, on the pass that notices; a file that comes back under the same
    /// name is a new file, and whoever kept a place in the old one must have
    /// dropped it by then.
    pub gone: Vec<PathBuf>,
}

/// How long a transcript goes unmodified before it is cold.
const COLD_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// How often anything not looked at on every pass is looked at anyway: a cold
/// transcript, and a directory whose modification time says nothing changed.
const COLD_EVERY: Duration = Duration::from_secs(5);

/// How long a directory must have been left alone, when it was read, for its
/// modification time to vouch for that reading.
///
/// A modification time is only as fine as the clock that stamps it. An entry
/// created in the same tick as the one before it leaves the time where it
/// was, so a directory read just after it changed may be changed again with
/// nothing to show for it. Such a directory is read again on every pass until
/// its time is safely in the past.
const SETTLED_AFTER: Duration = Duration::from_secs(2);

/// How long a transcript stays hot after [`Scanner::wake`] names it.
const WOKEN_FOR: Duration = Duration::from_secs(60);

/// How many ways [`COLD_EVERY`] is divided when spreading work across it.
const SLOTS: u32 = 64;

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
}

/// pi's session directory, relocated the way pi itself resolves it:
/// `PI_CODING_AGENT_SESSION_DIR`, then `PI_CODING_AGENT_DIR`'s `sessions/`. A
/// `sessionDir` in pi's settings.json is not followed; that file is pi's to
/// parse.
fn pi_root(home: &Path) -> PathBuf {
    match (
        std::env::var_os("PI_CODING_AGENT_SESSION_DIR"),
        std::env::var_os("PI_CODING_AGENT_DIR"),
    ) {
        (Some(d), _) if !d.is_empty() => PathBuf::from(d),
        (_, Some(d)) if !d.is_empty() => PathBuf::from(d).join("sessions"),
        _ => home.join(".pi/agent/sessions"),
    }
}

/// The two clocks a pass is made by: the one files are stamped with, and one
/// that only goes forwards, for deciding when to look again.
#[derive(Clone, Copy)]
struct Now {
    wall: SystemTime,
    mono: Duration,
}

/// The modification times that fall within some span ending now.
///
/// Worked out once a pass, so that asking it of each of thousands of files is
/// a comparison and not arithmetic on clocks.
#[derive(Clone, Copy)]
enum Since {
    /// A span longer than time itself.
    Ever,
    After(SystemTime),
    /// A span of no length at all.
    Never,
}

impl Since {
    fn last(span: Duration, wall: SystemTime) -> Self {
        match wall.checked_sub(span) {
            _ if span.is_zero() => Self::Never,
            Some(start) => Self::After(start),
            None => Self::Ever,
        }
    }

    /// A time ahead of the clock is no time ago, and so within any span.
    fn includes(self, modified: SystemTime) -> bool {
        match self {
            Self::Ever => true,
            Self::After(start) => modified > start,
            Self::Never => false,
        }
    }
}

/// What is remembered of a file that may be a transcript.
#[derive(Clone, Copy, Default)]
struct Seen {
    /// When it was last modified, as of the last look. `None` until it has
    /// been looked at, and while there is no such file.
    modified: Option<SystemTime>,
    /// When a cold file is next looked at.
    due: Duration,
    /// Looked at on every pass until then, whatever its age.
    woken_until: Duration,
}

/// One entry of a directory: a subdirectory, or a file that may be a
/// transcript. Nothing else is kept.
struct Child {
    name: OsString,
    path: PathBuf,
    is_dir: bool,
    jsonl: bool,
    seen: Cell<Seen>,
}

/// A directory as it was last read.
struct Listing {
    modified: SystemTime,
    /// Whether `modified` was far enough in the past, at the time of reading,
    /// that any later change must have moved it.
    settled: bool,
    /// Read again by then, changed or not.
    again: Duration,
    /// The last pass that asked for it. A listing nobody asks for belongs to
    /// a directory that is no longer there.
    pass: u64,
    /// Sorted by name.
    children: Rc<[Child]>,
}

/// Finds live transcripts pass after pass, remembering enough between passes
/// not to walk everything each time.
pub struct Scanner {
    home: PathBuf,
    pi: PathBuf,
    listings: HashMap<PathBuf, Listing>,
    nothing: Rc<[Child]>,
    started: Instant,
    now: Now,
    /// What this pass counts as hot, and as recent enough to report.
    hot: Since,
    recent: Since,
    pass: u64,
    slot: u32,
    gone: Vec<PathBuf>,
}

impl Default for Scanner {
    fn default() -> Self {
        let home = home();
        let pi = pi_root(&home);
        Self::rooted(home, pi)
    }
}

impl Scanner {
    fn rooted(home: PathBuf, pi: PathBuf) -> Self {
        Self {
            home,
            pi,
            listings: HashMap::new(),
            nothing: Rc::from(Vec::new()),
            started: Instant::now(),
            now: Now {
                wall: SystemTime::UNIX_EPOCH,
                mono: Duration::ZERO,
            },
            hot: Since::Never,
            recent: Since::Never,
            pass: 0,
            slot: 0,
            gone: Vec::new(),
        }
    }

    /// Every transcript touched within `within`, across every agent, and
    /// every transcript that has gone since the pass before.
    pub fn scan(&mut self, within: Duration) -> Pass {
        let now = Now {
            wall: SystemTime::now(),
            mono: self.started.elapsed(),
        };
        self.scan_at(within, now)
    }

    fn scan_at(&mut self, within: Duration, now: Now) -> Pass {
        self.now = now;
        self.hot = Since::last(COLD_AFTER, now.wall);
        self.recent = Since::last(within, now.wall);
        self.pass += 1;
        let mut active = Vec::new();
        self.claude(&mut active);
        self.codex(&mut active);
        self.agy(&mut active);
        self.pi(&mut active);
        self.forget_unvisited();
        Pass {
            active,
            gone: std::mem::take(&mut self.gone),
        }
    }

    /// Treat a transcript as hot for the next minute, however old it is.
    ///
    /// An agent's hook registers a session when it starts and on each prompt,
    /// and names the transcript. That is the earliest anything here hears of
    /// a session being resumed, and it comes just before the transcript is
    /// written to, so a session resumed after days is followed from its first
    /// line rather than from whenever its turn to be looked at comes round.
    /// A path this has never listed is left alone: a new file is hot anyway.
    pub fn wake(&mut self, transcript: &Path) {
        self.wake_until(transcript, self.started.elapsed() + WOKEN_FOR);
    }

    fn wake_until(&mut self, transcript: &Path, until: Duration) {
        let (Some(dir), Some(name)) = (transcript.parent(), transcript.file_name()) else {
            return;
        };
        let Some(listing) = self.listings.get(dir) else {
            return;
        };
        let found = listing
            .children
            .binary_search_by(|child| child.name.as_os_str().cmp(name));
        if let Ok(index) = found {
            let child = &listing.children[index];
            child.seen.set(Seen {
                woken_until: until,
                ..child.seen.get()
            });
        }
    }

    /// Claude Code: ~/.claude/projects/<slug>/<session>.jsonl, with subagents in
    /// ~/.claude/projects/<slug>/<session>/subagents/agent-<id>.jsonl
    fn claude(&mut self, out: &mut Vec<Found>) {
        let root = self.home.join(".claude/projects");
        for project in self.list(&root).iter().filter(|child| child.is_dir) {
            for entry in self.list(&project.path).iter() {
                if entry.jsonl {
                    self.consider(entry, Source::Claude, None, out);
                } else if entry.is_dir {
                    // A directory named for a session holds that session's
                    // subagents. It is asked for on every pass, there or not:
                    // nothing above it changes when it first appears.
                    let parent = entry.name.to_string_lossy();
                    let subagents = self.list(&entry.path.join("subagents"));
                    for agent in subagents.iter().filter(|child| child.jsonl) {
                        self.consider(agent, Source::Claude, Some(&*parent), out);
                    }
                }
            }
        }
    }

    /// Codex: ~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl. Subagents
    /// get their own rollout rather than a nested directory, so parentage is
    /// only visible from the parent's own stream.
    fn codex(&mut self, out: &mut Vec<Found>) {
        let root = self.home.join(".codex/sessions");
        // Year, month, day: the layout is fixed and exactly three levels deep.
        for year in self.list(&root).iter().filter(|child| child.is_dir) {
            for month in self.list(&year.path).iter().filter(|child| child.is_dir) {
                for day in self.list(&month.path).iter().filter(|child| child.is_dir) {
                    for file in self.list(&day.path).iter() {
                        let rollout = file.name.as_encoded_bytes().starts_with(b"rollout-");
                        if rollout && file.jsonl {
                            self.consider(file, Source::Codex, None, out);
                        }
                    }
                }
            }
        }
    }

    /// agy: ~/.gemini/antigravity-cli/brain/<conversationId>/.system_generated/logs/transcript.jsonl
    ///
    /// `transcript_full.jsonl` sits beside it with the same records and
    /// untruncated content. Only one is followed — tailing both would double
    /// every event — and it is the shorter one, since what is clipped there is
    /// tool output rather than anything published.
    fn agy(&mut self, out: &mut Vec<Found>) {
        let root = self.home.join(".gemini/antigravity-cli/brain");
        for conversation in self.list(&root).iter().filter(|child| child.is_dir) {
            let logs = self.list(&conversation.path.join(".system_generated/logs"));
            for file in logs.iter().filter(|child| child.name == "transcript.jsonl") {
                self.consider(file, Source::Agy, None, out);
            }
        }
    }

    /// pi: ~/.pi/agent/sessions/--<cwd slug>--/<timestamp>_<session>.jsonl
    ///
    /// Both layouts are read. pi files sessions by working directory only
    /// under its default root; given a directory explicitly, it writes them
    /// flat into it. Reading only the per-project level found no session at
    /// all for anyone who had relocated it, and said nothing about it.
    fn pi(&mut self, out: &mut Vec<Found>) {
        let root = self.pi.clone();
        for entry in self.list(&root).iter() {
            if entry.jsonl {
                self.consider(entry, Source::Pi, None, out);
            }
            if entry.is_dir {
                for file in self.list(&entry.path).iter().filter(|child| child.jsonl) {
                    self.consider(file, Source::Pi, None, out);
                }
            }
        }
    }

    /// Bring what is known of one candidate up to date, if this is a pass
    /// that looks at it, and report it if it was modified recently enough.
    fn consider(
        &mut self,
        child: &Child,
        source: Source,
        parent: Option<&str>,
        out: &mut Vec<Found>,
    ) {
        let mono = self.now.mono;
        let mut seen = child.seen.get();
        let look = match seen.modified {
            None => true,
            Some(modified) => {
                self.hot.includes(modified) || mono < seen.woken_until || mono >= seen.due
            }
        };
        if look {
            // Only a regular file. Anything else named like a transcript is
            // not one, and a fifo would block whoever opened it to read.
            let modified = std::fs::metadata(&child.path)
                .ok()
                .filter(|meta| meta.is_file())
                .and_then(|meta| meta.modified().ok());
            seen.due = mono
                + match (seen.modified, modified) {
                    // First sight: the thousands of cold files a first pass
                    // meets together are not looked at again together.
                    (None, _) => self.spread(),
                    (Some(_), None) => {
                        self.gone.push(child.path.clone());
                        COLD_EVERY
                    }
                    (Some(_), Some(_)) => COLD_EVERY,
                };
            seen.modified = modified;
            child.seen.set(seen);
        }
        if seen
            .modified
            .is_some_and(|modified| self.recent.includes(modified))
        {
            out.push(Found {
                path: child.path.clone(),
                source,
                parent_session: parent.map(str::to_string),
            });
        }
    }

    /// The entries of a directory: as last read if nothing can have changed
    /// since, and read again otherwise. Empty if it is not a directory.
    fn list(&mut self, dir: &Path) -> Rc<[Child]> {
        let Now { wall, mono } = self.now;
        // Modification time is read before the entries are. An entry created
        // between the two is then in the listing under a time that predates
        // it, which costs one needless read on the next pass; the other order
        // would hold a listing without the entry under a time that covers it.
        let modified = std::fs::metadata(dir)
            .ok()
            .filter(|meta| meta.is_dir())
            .and_then(|meta| meta.modified().ok());
        if let Some(held) = self.listings.get_mut(dir) {
            held.pass = self.pass;
            if held.settled && modified == Some(held.modified) && mono < held.again {
                return Rc::clone(&held.children);
            }
        }
        let previous = self.listings.remove(dir).map(|listing| listing.children);
        let fresh = modified.and_then(|modified| Some((modified, read(dir)?)));
        let Some((modified, children)) = fresh else {
            for child in previous.iter().flat_map(|children| children.iter()) {
                self.lose(child);
            }
            return Rc::clone(&self.nothing);
        };
        // Both are sorted by name, so what is known of an entry that is still
        // there carries over in one walk down the two together.
        if let Some(previous) = &previous {
            let mut before = previous.iter().peekable();
            for child in &children {
                while let Some(lost) = before.next_if(|old| old.name < child.name) {
                    self.lose(lost);
                }
                if let Some(same) = before.next_if(|old| old.name == child.name) {
                    child.seen.set(same.seen.get());
                }
            }
            for lost in before {
                self.lose(lost);
            }
        }
        let children: Rc<[Child]> = children.into();
        let again = mono
            + match previous {
                Some(_) => COLD_EVERY,
                None => self.spread(),
            };
        self.listings.insert(
            dir.to_path_buf(),
            Listing {
                modified,
                settled: wall
                    .duration_since(modified)
                    .is_ok_and(|age| age >= SETTLED_AFTER),
                again,
                pass: self.pass,
                children: Rc::clone(&children),
            },
        );
        children
    }

    /// An entry that is no longer listed. If it was a transcript it is gone,
    /// once the file itself agrees: a directory that could not be read just
    /// now lists nothing, and that is not every file in it being deleted.
    fn lose(&mut self, child: &Child) {
        if child.seen.get().modified.is_some() && !child.path.exists() {
            self.gone.push(child.path.clone());
        }
    }

    /// Drop the listings no walk asked for this pass. Each belongs to a
    /// directory that went with its parent, and took its transcripts along.
    fn forget_unvisited(&mut self) {
        let pass = self.pass;
        let mut dropped = Vec::new();
        self.listings.retain(|_, listing| {
            if listing.pass != pass {
                dropped.push(Rc::clone(&listing.children));
            }
            listing.pass == pass
        });
        for children in dropped {
            for child in children.iter() {
                self.lose(child);
            }
        }
    }

    /// A delay somewhere within one cold interval, a different one each time.
    ///
    /// Whatever is first seen together would otherwise fall due together
    /// forever after: one pass in fifteen doing all the work the others
    /// skipped. Spread, each pass does a fifteenth of it.
    fn spread(&mut self) -> Duration {
        self.slot = (self.slot + 1) % SLOTS;
        COLD_EVERY * self.slot / SLOTS
    }
}

/// Read a directory's subdirectories and possible transcripts, sorted by name.
fn read(dir: &Path) -> Option<Vec<Child>> {
    let mut children: Vec<Child> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let jsonl = path
                .extension()
                .is_some_and(|extension| extension == "jsonl");
            // The entry says what it is without a stat, unless it is a link,
            // which is followed as opening it would.
            let is_dir = match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_dir(),
                _ => path.is_dir(),
            };
            (jsonl || is_dir).then(|| Child {
                name: entry.file_name(),
                path,
                is_dir,
                jsonl,
                seen: Cell::default(),
            })
        })
        .collect();
    children.sort_by(|a, b| a.name.cmp(&b.name));
    Some(children)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MINUTE: Duration = Duration::from_secs(60);
    const HOUR: Duration = Duration::from_secs(60 * 60);
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    /// The default window: what `--within` is unless it is given.
    const WINDOW: Duration = Duration::from_secs(30 * 60);

    /// A home directory of its own, and a clock that is moved by hand.
    ///
    /// The clock starts an hour ahead of the real one. Files are given the
    /// times a test says, but directories are stamped by the real clock as
    /// they are written to, and an hour ahead of that they all read as
    /// settled unless a test stamps one itself.
    struct World {
        home: PathBuf,
        start: SystemTime,
        elapsed: Duration,
        scanner: Scanner,
    }

    impl World {
        fn new(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let home = std::env::temp_dir().join(format!(
                "agentbus-discover-{}-{name}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            let scanner = Scanner::rooted(home.clone(), home.join(".pi/agent/sessions"));
            Self {
                home,
                start: SystemTime::now() + HOUR,
                elapsed: Duration::ZERO,
                scanner,
            }
        }

        fn wall(&self) -> SystemTime {
            self.start + self.elapsed
        }

        fn now(&self) -> Now {
            Now {
                wall: self.wall(),
                mono: self.elapsed,
            }
        }

        fn tick(&mut self, by: Duration) {
            self.elapsed += by;
        }

        /// One pass of the observer's loop later.
        fn pass(&mut self) {
            self.tick(Duration::from_millis(300));
        }

        /// Write a transcript last modified `age` ago.
        fn write(&self, relative: &str, age: Duration) -> PathBuf {
            let path = self.home.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{}\n").unwrap();
            self.touch(&path, age);
            path
        }

        /// Stamp a file or directory as last modified `age` ago.
        fn touch(&self, path: &Path, age: Duration) {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(self.wall() - age)
                .unwrap();
        }

        fn scan(&mut self, within: Duration) -> Pass {
            let now = self.now();
            self.scanner.scan_at(within, now)
        }

        fn active(&mut self, within: Duration) -> BTreeSet<PathBuf> {
            self.scan(within)
                .active
                .into_iter()
                .map(|found| found.path)
                .collect()
        }

        /// Leave the scanner holding every directory as settled, and good
        /// for a whole interval, under a time the next change is certain to
        /// move: each is stamped as modified a day ago and then read again.
        ///
        /// Left as the real clock stamped them, two changes a test makes back
        /// to back can land in one tick and share a time. And a directory's
        /// first reading is good for only a part of an interval, so that not
        /// all of them fall due together; it is the reading after that one
        /// which shows what is believed and for how long.
        fn settle(&mut self) {
            self.scan(WINDOW);
            let mut dirs = vec![self.home.clone()];
            while let Some(dir) = dirs.pop() {
                for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                    if entry.file_type().unwrap().is_dir() {
                        dirs.push(entry.path());
                    }
                }
                self.touch(&dir, DAY);
            }
            self.pass();
            self.scan(WINDOW);
        }

        /// Make a change that leaves the directory's modification time where
        /// it was, as one made in the same clock tick as the last would.
        fn unnoticed(&self, dir: &Path, change: impl FnOnce()) {
            let before = std::fs::metadata(dir).unwrap().modified().unwrap();
            change();
            std::fs::File::open(dir)
                .unwrap()
                .set_modified(before)
                .unwrap();
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn set(paths: &[&PathBuf]) -> BTreeSet<PathBuf> {
        paths.iter().map(|path| (*path).clone()).collect()
    }

    #[test]
    fn every_agents_layout_is_read_and_a_subagent_names_its_parent() {
        let mut world = World::new("layouts");
        let claude = world.write(".claude/projects/-home-u-src/s1.jsonl", MINUTE);
        let subagent = world.write(
            ".claude/projects/-home-u-src/s1/subagents/agent-a1.jsonl",
            MINUTE,
        );
        let codex = world.write(
            ".codex/sessions/2026/11/27/rollout-2026-11-27-abc.jsonl",
            MINUTE,
        );
        let agy = world.write(
            ".gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript.jsonl",
            MINUTE,
        );
        let pi = world.write(".pi/agent/sessions/--home-u--/2026_s.jsonl", MINUTE);
        let pi_flat = world.write(".pi/agent/sessions/2026_flat.jsonl", MINUTE);
        // Beside them, things that are not transcripts.
        world.write(
            ".claude/projects/-home-u-src/s1/subagents/agent-a1.meta.json",
            MINUTE,
        );
        world.write(".claude/projects/-home-u-src/memory/note.md", MINUTE);
        world.write(".codex/sessions/2026/11/27/other.jsonl", MINUTE);
        world.write(
            ".gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript_full.jsonl",
            MINUTE,
        );
        world.write(".gemini/antigravity-cli/brain/c2/notes.jsonl", MINUTE);

        let found = world.scan(WINDOW).active;
        let mut got: Vec<(PathBuf, Source, Option<String>)> = found
            .into_iter()
            .map(|found| (found.path, found.source, found.parent_session))
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected = vec![
            (claude, Source::Claude, None),
            (subagent, Source::Claude, Some("s1".to_string())),
            (codex, Source::Codex, None),
            (agy, Source::Agy, None),
            (pi, Source::Pi, None),
            (pi_flat, Source::Pi, None),
        ];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, expected);
    }

    #[test]
    fn only_what_was_modified_within_the_window_is_active() {
        let mut world = World::new("window");
        let recent = world.write(".claude/projects/p/recent.jsonl", 10 * MINUTE);
        let idle = world.write(".claude/projects/p/idle.jsonl", 2 * HOUR);
        let old = world.write(".claude/projects/p/old.jsonl", 3 * DAY);
        assert_eq!(world.active(WINDOW), set(&[&recent]));
        assert_eq!(world.active(Duration::MAX), set(&[&recent, &idle, &old]));
        // Time passing is enough to age one out, with nothing written.
        world.tick(25 * MINUTE);
        assert!(world.active(WINDOW).is_empty());
    }

    /// A file stamped ahead of the clock was modified no time ago: recent
    /// under any window that has a length, and under none that has not.
    #[test]
    fn a_time_ahead_of_the_clock_is_no_time_ago() {
        let mut world = World::new("ahead");
        let ahead = world.write(".claude/projects/p/ahead.jsonl", Duration::ZERO);
        std::fs::File::open(&ahead)
            .unwrap()
            .set_modified(world.wall() + HOUR)
            .unwrap();
        let exact = world.write(".claude/projects/p/exact.jsonl", WINDOW);
        let inside = world.write(
            ".claude/projects/p/inside.jsonl",
            WINDOW - Duration::from_nanos(1),
        );
        // Exactly the window ago is outside it; a nanosecond less is inside.
        assert_eq!(world.active(WINDOW), set(&[&ahead, &inside]));
        assert_eq!(world.active(Duration::from_nanos(1)), set(&[&ahead]));
        assert!(world.active(Duration::ZERO).is_empty());
        assert_eq!(world.active(Duration::MAX), set(&[&ahead, &exact, &inside]));
    }

    #[test]
    fn a_transcript_idle_for_less_than_a_day_is_followed_the_pass_it_wakes() {
        let mut world = World::new("hot");
        let path = world.write(".claude/projects/p/s.jsonl", 23 * HOUR);
        assert!(world.active(WINDOW).is_empty());
        world.pass();
        world.touch(&path, Duration::ZERO);
        assert_eq!(world.active(WINDOW), set(&[&path]));
    }

    /// The trade this module makes, at its edges: a cold transcript's change
    /// is not seen until its turn, and its turn is never more than
    /// `COLD_EVERY` after the last one.
    #[test]
    fn a_cold_transcript_is_looked_at_once_per_interval() {
        let mut world = World::new("cold");
        let path = world.write(".codex/sessions/2026/11/20/rollout-a.jsonl", 3 * DAY);
        assert!(world.active(WINDOW).is_empty());
        // Its first turn falls somewhere inside the first interval; by the
        // end of it the turn has been taken and the next is a whole one on.
        world.tick(COLD_EVERY);
        assert!(world.active(WINDOW).is_empty());

        world.pass();
        world.touch(&path, Duration::ZERO);
        assert!(world.active(WINDOW).is_empty());
        world.tick(COLD_EVERY - Duration::from_millis(301));
        assert!(world.active(WINDOW).is_empty());
        world.tick(Duration::from_millis(1));
        assert_eq!(world.active(WINDOW), set(&[&path]));
        // And from then it is hot.
        world.tick(40 * MINUTE);
        assert!(world.active(WINDOW).is_empty());
        world.pass();
        world.touch(&path, Duration::ZERO);
        assert_eq!(world.active(WINDOW), set(&[&path]));
    }

    #[test]
    fn a_cold_transcript_that_is_woken_is_followed_at_once() {
        let mut world = World::new("wake");
        let path = world.write(".claude/projects/p/s.jsonl", 3 * DAY);
        let other = world.write(".claude/projects/p/other.jsonl", 3 * DAY);
        world.active(WINDOW);
        world.tick(COLD_EVERY);
        world.active(WINDOW);

        // The hook fires, and then the agent writes.
        world.pass();
        let until = world.elapsed + WOKEN_FOR;
        world.scanner.wake_until(&path, until);
        assert!(world.active(WINDOW).is_empty());
        world.pass();
        world.touch(&path, Duration::ZERO);
        world.touch(&other, Duration::ZERO);
        // The one that was named, and not the one beside it.
        assert_eq!(world.active(WINDOW), set(&[&path]));
    }

    #[test]
    fn waking_a_path_nobody_has_listed_does_nothing() {
        let mut world = World::new("wake-unknown");
        world.write(".claude/projects/p/s.jsonl", MINUTE);
        world.active(WINDOW);
        for path in ["/", "", "relative.jsonl", "/nowhere/at/all.jsonl"] {
            world.scanner.wake_until(Path::new(path), Duration::MAX);
        }
        let unlisted = world.home.join(".claude/projects/p/unlisted.jsonl");
        world.scanner.wake_until(&unlisted, Duration::MAX);
        assert_eq!(world.active(WINDOW).len(), 1);
    }

    #[test]
    fn a_new_transcript_is_found_the_pass_it_appears() {
        let mut world = World::new("new");
        let first = world.write(".claude/projects/p/first.jsonl", MINUTE);
        world.settle();

        world.pass();
        let second = world.write(".claude/projects/p/second.jsonl", Duration::ZERO);
        assert_eq!(world.active(WINDOW), set(&[&first, &second]));

        // Likewise a whole new project, and a subagent of an old session.
        world.settle();
        world.pass();
        let elsewhere = world.write(".claude/projects/q/third.jsonl", Duration::ZERO);
        let subagent = world.write(
            ".claude/projects/p/first/subagents/agent-a.jsonl",
            Duration::ZERO,
        );
        assert_eq!(
            world.active(WINDOW),
            set(&[&first, &second, &elsewhere, &subagent])
        );

        // And a subagent beside that one, in a directory already listed.
        world.settle();
        world.pass();
        let another = world.write(
            ".claude/projects/p/first/subagents/agent-b.jsonl",
            Duration::ZERO,
        );
        assert_eq!(
            world.active(WINDOW),
            set(&[&first, &second, &elsewhere, &subagent, &another])
        );
    }

    /// A directory read in the same tick it changed in can change again
    /// without its modification time moving. It is not trusted yet.
    #[test]
    fn a_directory_that_has_only_just_changed_is_read_again() {
        let mut world = World::new("unsettled");
        let first = world.write(".claude/projects/p/first.jsonl", MINUTE);
        let project = first.parent().unwrap().to_path_buf();
        world.settle();
        // Changed a moment ago, and read while that is still so.
        world.pass();
        world.touch(&project, SETTLED_AFTER - Duration::from_millis(1));
        assert_eq!(world.active(WINDOW), set(&[&first]));

        world.pass();
        let mut second = PathBuf::new();
        world.unnoticed(&project, || {
            second = world.write(".claude/projects/p/second.jsonl", Duration::ZERO);
        });
        assert_eq!(world.active(WINDOW), set(&[&first, &second]));

        // By now the time is far enough back to vouch for that reading.
        world.pass();
        let mut third = PathBuf::new();
        world.unnoticed(&project, || {
            third = world.write(".claude/projects/p/third.jsonl", Duration::ZERO);
        });
        assert_eq!(world.active(WINDOW), set(&[&first, &second]));
    }

    /// The other side of that: a settled directory's listing is believed,
    /// which is the saving, and is still read afresh once an interval, which
    /// bounds what believing it can cost.
    #[test]
    fn a_settled_directory_is_believed_but_not_for_longer_than_the_interval() {
        let mut world = World::new("settled");
        let first = world.write(".claude/projects/p/first.jsonl", MINUTE);
        let project = first.parent().unwrap().to_path_buf();
        world.settle();

        world.pass();
        let mut second = PathBuf::new();
        world.unnoticed(&project, || {
            second = world.write(".claude/projects/p/second.jsonl", Duration::ZERO);
        });
        assert_eq!(world.active(WINDOW), set(&[&first]));
        world.tick(COLD_EVERY - Duration::from_millis(301));
        assert_eq!(world.active(WINDOW), set(&[&first]));
        world.tick(Duration::from_millis(1));
        assert_eq!(world.active(WINDOW), set(&[&first, &second]));
    }

    #[test]
    fn a_removed_transcript_is_reported_gone_exactly_once() {
        let mut world = World::new("gone");
        let kept = world.write(".claude/projects/p/kept.jsonl", MINUTE);
        // Cold, so that only the directory can say it has gone.
        let removed = world.write(".claude/projects/p/removed.jsonl", 3 * DAY);
        assert!(world.scan(WINDOW).gone.is_empty());
        world.settle();

        world.pass();
        std::fs::remove_file(&removed).unwrap();
        let pass = world.scan(WINDOW);
        assert_eq!(pass.gone, std::slice::from_ref(&removed));
        assert_eq!(pass.active.len(), 1);
        assert_eq!(pass.active[0].path, kept);
        world.pass();
        assert!(world.scan(WINDOW).gone.is_empty());

        // Back under the same name: found as new, having been reported gone.
        world.settle();
        world.pass();
        world.write(".claude/projects/p/removed.jsonl", Duration::ZERO);
        let pass = world.scan(WINDOW);
        assert!(pass.gone.is_empty());
        assert_eq!(pass.active.len(), 2);
    }

    /// A hot transcript is stat'd every pass, so its going is noticed there
    /// even when the directory gives no sign.
    #[test]
    fn a_hot_transcript_removed_unnoticed_is_gone_the_same_pass() {
        let mut world = World::new("gone-hot");
        let removed = world.write(".claude/projects/p/removed.jsonl", MINUTE);
        let project = removed.parent().unwrap().to_path_buf();
        world.settle();
        world.pass();
        world.unnoticed(&project, || std::fs::remove_file(&removed).unwrap());
        let pass = world.scan(WINDOW);
        assert_eq!(pass.gone, std::slice::from_ref(&removed));
        assert!(pass.active.is_empty());
        world.pass();
        assert!(world.scan(WINDOW).gone.is_empty());
    }

    #[test]
    fn a_removed_directory_takes_its_transcripts_with_it() {
        let mut world = World::new("gone-dir");
        let kept = world.write(".claude/projects/p/kept.jsonl", MINUTE);
        let session = world.write(".claude/projects/q/s.jsonl", MINUTE);
        let subagent = world.write(".claude/projects/q/s/subagents/agent-a.jsonl", 3 * DAY);
        let day = world.write(".codex/sessions/2026/11/20/rollout-a.jsonl", 3 * DAY);
        assert_eq!(world.scan(Duration::MAX).active.len(), 4);

        world.pass();
        std::fs::remove_dir_all(world.home.join(".claude/projects/q")).unwrap();
        std::fs::remove_dir_all(world.home.join(".codex/sessions/2026")).unwrap();
        let pass = world.scan(Duration::MAX);
        let gone: BTreeSet<PathBuf> = pass.gone.into_iter().collect();
        assert_eq!(gone, set(&[&session, &subagent, &day]));
        assert_eq!(pass.active.len(), 1);
        assert_eq!(pass.active[0].path, kept);
        world.pass();
        assert!(world.scan(Duration::MAX).gone.is_empty());
    }

    /// Nothing that is merely unreadable for a moment is reported gone:
    /// whoever is told a transcript has gone forgets how far it had read.
    #[test]
    fn a_directory_that_cannot_be_listed_is_not_a_directory_of_deleted_files() {
        use std::os::unix::fs::PermissionsExt;
        let mut world = World::new("unreadable");
        let path = world.write(".claude/projects/p/s.jsonl", 3 * DAY);
        let project = path.parent().unwrap().to_path_buf();
        assert_eq!(world.scan(Duration::MAX).active.len(), 1);

        // Searchable but not readable: the file is there, the listing is not.
        let mode = |mode| std::fs::set_permissions(&project, std::fs::Permissions::from_mode(mode));
        mode(0o300).unwrap();
        if std::fs::read_dir(&project).is_ok() {
            // Running as root, which no permission stops.
            mode(0o700).unwrap();
            return;
        }
        world.tick(COLD_EVERY);
        let pass = world.scan(Duration::MAX);
        mode(0o700).unwrap();
        assert!(pass.gone.is_empty());
        assert!(pass.active.is_empty());

        world.tick(COLD_EVERY);
        let pass = world.scan(Duration::MAX);
        assert!(pass.gone.is_empty());
        assert_eq!(pass.active.len(), 1);
    }

    #[test]
    fn a_link_to_a_directory_is_followed() {
        let mut world = World::new("link");
        let real = world.write("elsewhere/s.jsonl", MINUTE);
        std::fs::create_dir_all(world.home.join(".claude/projects")).unwrap();
        std::os::unix::fs::symlink(
            real.parent().unwrap(),
            world.home.join(".claude/projects/linked"),
        )
        .unwrap();
        assert_eq!(
            world.active(WINDOW),
            set(&[&world.home.join(".claude/projects/linked/s.jsonl")])
        );
    }

    #[test]
    fn something_named_like_a_transcript_that_is_not_a_file_is_not_one() {
        let mut world = World::new("not-a-file");
        std::fs::create_dir_all(world.home.join(".claude/projects/p/dir.jsonl")).unwrap();
        let real = world.write(".claude/projects/p/s.jsonl", MINUTE);
        let pass = world.scan(Duration::MAX);
        assert_eq!(pass.active.len(), 1);
        assert_eq!(pass.active[0].path, real);
        assert!(pass.gone.is_empty());
    }

    /// What a first pass meets together must not all fall due together.
    #[test]
    fn cold_transcripts_first_seen_together_are_looked_at_in_turn() {
        let mut world = World::new("spread");
        let paths: Vec<PathBuf> = (0..SLOTS * 2)
            .map(|n| {
                world.write(
                    &format!(".codex/sessions/2026/11/20/rollout-{n:03}.jsonl"),
                    3 * DAY,
                )
            })
            .collect();
        world.active(WINDOW);
        // All modified at once, just after that first look.
        for path in &paths {
            world.touch(path, Duration::ZERO);
        }
        let mut seen = Vec::new();
        for _ in 0..20 {
            world.pass();
            seen.push(world.active(WINDOW).len());
        }
        // Found a few at a time, and all of them within the interval.
        assert_eq!(*seen.last().unwrap(), paths.len());
        assert!(seen[0] < paths.len() / 4, "{seen:?}");
        let steps = seen.windows(2).filter(|pair| pair[0] != pair[1]).count();
        assert!(steps >= 8, "{seen:?}");
    }

    mod property {
        use super::*;
        use proptest::prelude::*;
        use proptest::test_runner::TestCaseError;

        /// The walk this module used to make on every pass: read everything,
        /// stat everything, remember nothing. What a `Scanner` reports must
        /// be what this would, once it has had an interval to catch up.
        fn walk(home: &Path, within: Duration, wall: SystemTime) -> BTreeSet<Reported> {
            let recent = |path: &Path| {
                std::fs::metadata(path)
                    .ok()
                    .filter(|meta| meta.is_file())
                    .and_then(|meta| meta.modified().ok())
                    .is_some_and(|t| wall.duration_since(t).unwrap_or_default() < within)
            };
            let jsonl = |path: &Path| path.extension().is_some_and(|x| x == "jsonl");
            let entries = |dir: &Path| -> Vec<PathBuf> {
                std::fs::read_dir(dir)
                    .map(|d| d.flatten().map(|e| e.path()).collect())
                    .unwrap_or_default()
            };
            let dirs = |dir: &Path| -> Vec<PathBuf> {
                entries(dir).into_iter().filter(|p| p.is_dir()).collect()
            };
            let mut out = BTreeSet::new();
            for project in entries(&home.join(".claude/projects")) {
                for p in entries(&project) {
                    if jsonl(&p) {
                        if recent(&p) {
                            out.insert((p, Source::Claude as u8, None));
                        }
                        continue;
                    }
                    let parent = p.file_name().map(|s| s.to_string_lossy().to_string());
                    for a in entries(&p.join("subagents")) {
                        if jsonl(&a) && recent(&a) {
                            out.insert((a, Source::Claude as u8, parent.clone()));
                        }
                    }
                }
            }
            for year in dirs(&home.join(".codex/sessions")) {
                for month in dirs(&year) {
                    for day in dirs(&month) {
                        for p in entries(&day) {
                            let rollout = p
                                .file_name()
                                .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"));
                            if rollout && jsonl(&p) && recent(&p) {
                                out.insert((p, Source::Codex as u8, None));
                            }
                        }
                    }
                }
            }
            for conversation in dirs(&home.join(".gemini/antigravity-cli/brain")) {
                let p = conversation.join(".system_generated/logs/transcript.jsonl");
                if recent(&p) {
                    out.insert((p, Source::Agy as u8, None));
                }
            }
            let root = home.join(".pi/agent/sessions");
            for dir in std::iter::once(root.clone()).chain(dirs(&root)) {
                for p in entries(&dir) {
                    if jsonl(&p) && recent(&p) {
                        out.insert((p, Source::Pi as u8, None));
                    }
                }
            }
            out
        }

        /// A transcript as reported: its path, source and parent session.
        type Reported = (PathBuf, u8, Option<String>);

        /// Every transcript a case can write. Few enough that operations
        /// collide: written, removed, written again, its directory removed.
        const FILES: &[&str] = &[
            ".claude/projects/p0/s0.jsonl",
            ".claude/projects/p0/s1.jsonl",
            ".claude/projects/p0/s0/subagents/agent-a0.jsonl",
            ".claude/projects/p0/s0/subagents/agent-a1.jsonl",
            ".claude/projects/p1/s0.jsonl",
            ".claude/projects/p1/s0/subagents/agent-a0.jsonl",
            ".codex/sessions/2026/11/01/rollout-x0.jsonl",
            ".codex/sessions/2026/11/01/rollout-x1.jsonl",
            ".codex/sessions/2026/12/01/rollout-x0.jsonl",
            ".gemini/antigravity-cli/brain/c0/.system_generated/logs/transcript.jsonl",
            ".gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript.jsonl",
            ".pi/agent/sessions/--d0--/t0.jsonl",
            ".pi/agent/sessions/--d0--/t1.jsonl",
            ".pi/agent/sessions/flat.jsonl",
        ];

        /// Directories a case can remove whole.
        const DIRS: &[&str] = &[
            ".claude/projects/p0",
            ".claude/projects/p0/s0",
            ".claude/projects/p0/s0/subagents",
            ".claude/projects/p1",
            ".codex/sessions/2026/11",
            ".codex/sessions/2026",
            ".gemini/antigravity-cli/brain/c0",
            ".gemini/antigravity-cli/brain/c0/.system_generated/logs",
            ".pi/agent/sessions/--d0--",
            ".pi/agent/sessions",
        ];

        #[derive(Clone, Debug)]
        enum Op {
            /// Write (or rewrite) a transcript, last modified this long ago.
            Write(usize, Duration),
            /// Stamp an existing transcript as modified just now.
            Touch(usize),
            Remove(usize),
            RemoveDir(usize),
            /// Let the scanner pass, this many milliseconds on from the last
            /// time it did, with nothing said about how current it is.
            Pass(u64),
            /// Let a whole interval go by, then hold the scanner to the walk.
            Settle,
        }

        fn op() -> impl Strategy<Value = Op> {
            let age = prop_oneof![
                Just(Duration::ZERO),
                Just(10 * MINUTE),
                Just(2 * HOUR),
                Just(3 * DAY),
            ];
            prop_oneof![
                4 => (0..FILES.len(), age).prop_map(|(file, age)| Op::Write(file, age)),
                3 => (0..FILES.len()).prop_map(Op::Touch),
                2 => (0..FILES.len()).prop_map(Op::Remove),
                1 => (0..DIRS.len()).prop_map(Op::RemoveDir),
                4 => (0..6000u64).prop_map(Op::Pass),
                3 => Just(Op::Settle),
            ]
        }

        /// What the generated cases got as far as, so that a generator which
        /// has stopped reaching a case fails rather than passing for nothing.
        #[derive(Default)]
        struct Reached {
            found: AtomicUsize,
            lagged: AtomicUsize,
            gone: AtomicUsize,
            came_back: AtomicUsize,
            emptied: AtomicUsize,
        }

        fn run(ops: &[Op], within: Duration, reached: &Reached) -> Result<(), TestCaseError> {
            let mut world = World::new("property");
            // What a consumer following the reports would be holding, and
            // what it has been told to let go of.
            let mut held: BTreeSet<PathBuf> = BTreeSet::new();
            let mut dropped: BTreeSet<PathBuf> = BTreeSet::new();
            let mut follow = |world: &mut World| -> Result<BTreeSet<Reported>, TestCaseError> {
                let pass = world.scan(within);
                let mut gone = BTreeSet::new();
                for path in pass.gone {
                    prop_assert!(!path.exists(), "{} reported gone", path.display());
                    prop_assert!(gone.insert(path.clone()), "{} gone twice", path.display());
                    // Not everything that goes was being held: outside the
                    // window, a transcript is known of without being active.
                    if held.remove(&path) {
                        reached.gone.fetch_add(1, Ordering::Relaxed);
                        dropped.insert(path);
                    }
                }
                let mut active = BTreeSet::new();
                for found in pass.active {
                    if dropped.remove(&found.path) {
                        reached.came_back.fetch_add(1, Ordering::Relaxed);
                    }
                    held.insert(found.path.clone());
                    active.insert((found.path, found.source as u8, found.parent_session));
                }
                Ok(active)
            };
            for op in ops.iter().chain([&Op::Settle]) {
                match op {
                    Op::Write(file, age) => {
                        world.write(FILES[*file], *age);
                    }
                    Op::Touch(file) => {
                        let path = world.home.join(FILES[*file]);
                        if path.exists() {
                            world.touch(&path, Duration::ZERO);
                        }
                    }
                    Op::Remove(file) => {
                        let _ = std::fs::remove_file(world.home.join(FILES[*file]));
                    }
                    Op::RemoveDir(dir) => {
                        let _ = std::fs::remove_dir_all(world.home.join(DIRS[*dir]));
                    }
                    Op::Pass(millis) => {
                        world.tick(Duration::from_millis(*millis));
                        let active = follow(&mut world)?;
                        if active != walk(&world.home, within, world.wall()) {
                            reached.lagged.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Op::Settle => {
                        world.tick(COLD_EVERY);
                        let active = follow(&mut world)?;
                        let walked = walk(&world.home, within, world.wall());
                        prop_assert_eq!(&active, &walked);
                        let counter = match walked.is_empty() {
                            true => &reached.emptied,
                            false => &reached.found,
                        };
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            // Whoever dropped what was reported gone, and nothing else, is
            // left holding only files that are still there.
            for path in &held {
                prop_assert!(path.exists(), "{} still held", path.display());
            }
            Ok(())
        }

        /// Whatever is written, touched and removed, and however the passes
        /// fall between: a pass made an interval after the last change
        /// reports exactly what a full walk would, and nothing is reported
        /// gone that is there, or twice, or left held that is not.
        #[test]
        fn a_scanner_catches_up_with_a_full_walk_within_one_interval() {
            let reached = Reached::default();
            let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
                cases: 256,
                ..ProptestConfig::default()
            });
            let strategy = (proptest::collection::vec(op(), 1..40), any::<bool>());
            runner
                .run(&strategy, |(ops, everything)| {
                    let within = if everything { Duration::MAX } else { WINDOW };
                    run(&ops, within, &reached)
                })
                .unwrap();
            let counts = [
                ("a settled pass found transcripts", &reached.found),
                ("a settled pass found none", &reached.emptied),
                ("a pass in between lagged the walk", &reached.lagged),
                ("a held transcript was reported gone", &reached.gone),
                ("a transcript came back after going", &reached.came_back),
            ];
            for (what, count) in counts {
                assert!(
                    count.load(Ordering::Relaxed) > 0,
                    "generator never reached: {what}"
                );
            }
        }
    }
}
