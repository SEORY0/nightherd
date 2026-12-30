//! Keeping the logs of conversations from growing without end.
//!
//! Three kinds of file grow with every message: a bot's log
//! (`messages/<bot>.jsonl`, see `store`), a room's transcript
//! (`rooms/<id>.jsonl`, see `rooms`) and the timeline of each conversation
//! (`timeline/*.jsonl`, see `timeline`). Each is compacted by the module that
//! owns it, with the store's lock held, by writing the new file beside the
//! old one and renaming it: a crash leaves the old file or the new one.
//!
//! What stays, in every one of them: the newest [`Policy::keep_entries`]
//! entries, everything of the last [`Policy::keep_ms`], and whatever still
//! waits for somebody (a message that is not delivered, an open question, an
//! approval, a draft, a handover) however old it is. What is older than both
//! goes, and a marker line says how much went and up to when, with what the
//! file's reader has to know of the part that is gone:
//!
//! - A timeline folds every update into its entry, which alone makes it much
//!   shorter, and its marker keeps the numbers that later lines go on from:
//!   the next `seq`, how far the store is mirrored, and the last thing said
//!   to the person, so that what was unread stays unread.
//! - A bot's log drops whole lines from its start, and its marker carries
//!   what replaying them gave: the counts of turns, the ids that were sent
//!   and answered, and for each message that went its id and its sender's
//!   key. A message sent again under a key from before the cut is still
//!   known as a repeat, though its words are gone.
//! - A room's transcript becomes one line for each message that stays, as it
//!   is now.
//!
//! Summaries (`summaries`), what the person has seen (`timeline/seen.json`)
//! and how far each chat was looked at for memory (`upkeep.json`) are files
//! of their own and are not touched: they go by `seq`, which never changes.
//!
//! The daemon looks now and then ([`Policy::every`]) and compacts only a
//! file that is over [`Policy::max_bytes`] or [`Policy::max_lines`].
//! `maintenance.compact`, which is `nightherd-botd compact`, does it when
//! asked, with `force` for files under those limits as well. Either way the
//! files of chats that nothing names any more are removed afterwards (see
//! `Blobs::gc`).

use serde::Serialize;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

/// When a log is compacted, and what is left of it.
#[derive(Clone, Debug)]
pub struct Policy {
    /// A file of more than this is compacted by itself.
    pub max_bytes: u64,
    /// Or one of more lines than this.
    pub max_lines: u64,
    /// So many of the newest entries stay, however old they are.
    pub keep_entries: usize,
    /// Everything newer than this stays, however much it is.
    pub keep_ms: u64,
    /// A file of a chat that nothing names is removed only when it is older
    /// than this: one that was just added may not be in its message yet.
    pub blob_min_age: Duration,
    /// How often the daemon looks.
    pub every: Duration,
    /// How long after its start it looks for the first time.
    pub first_after: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_bytes: 4 * 1024 * 1024,
            max_lines: 20_000,
            keep_entries: 500,
            keep_ms: 30 * 24 * 60 * 60 * 1000,
            blob_min_age: Duration::from_secs(60 * 60),
            every: Duration::from_secs(6 * 60 * 60),
            first_after: Duration::from_secs(5 * 60),
        }
    }
}

/// The ids and keys that the marker of a bot's log carries for what went:
/// the newest so many of each. Older ones are forgotten, so that the marker
/// itself cannot grow without end.
pub const MAX_CARRIED_KEYS: usize = 10_000;

/// What compacting one file came to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Trimmed {
    /// `messages`, `timeline` or `room`.
    pub log: &'static str,
    /// The bot, the conversation or the room.
    pub id: String,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub lines_before: u64,
    pub lines_after: u64,
    /// Entries (messages) that went this time.
    pub trimmed: u64,
}

impl Trimmed {
    pub fn reclaimed(&self) -> u64 {
        self.bytes_before.saturating_sub(self.bytes_after)
    }
}

/// How long a file is, and how many lines it has. A missing one has none.
pub fn measure(path: &Path) -> io::Result<(u64, u64)> {
    let mut file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, 0)),
        file => file?,
    };
    let (mut bytes, mut lines) = (0u64, 0u64);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        lines += buffer[..read].iter().filter(|b| **b == b'\n').count() as u64;
    }
    Ok((bytes, lines))
}

/// Whether a file is over what the policy lets it grow to. Its lines are
/// only counted when its size alone does not say.
pub fn over(path: &Path, policy: &Policy) -> bool {
    let Ok(found) = std::fs::metadata(path) else {
        return false;
    };
    if found.len() > policy.max_bytes {
        return true;
    }
    // A line is never shorter than this, so a smaller file cannot have too many.
    const LEAST_LINE: u64 = 16;
    found.len() / LEAST_LINE > policy.max_lines
        && measure(path).is_ok_and(|(_, lines)| lines > policy.max_lines)
}

/// The newest `most` of a list that grows at its end.
pub fn newest<T>(mut list: Vec<T>, most: usize) -> Vec<T> {
    let over = list.len().saturating_sub(most);
    list.drain(..over);
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_over_by_its_size_or_by_its_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.jsonl");
        let policy = Policy {
            max_bytes: 1000,
            max_lines: 10,
            ..Policy::default()
        };
        assert!(!over(&path, &policy));
        assert_eq!(measure(&path).unwrap(), (0, 0));
        std::fs::write(&path, "{\"seq\":1,\"a\":\"0123456789\"}\n".repeat(10)).unwrap();
        assert_eq!(measure(&path).unwrap(), (270, 10));
        assert!(!over(&path, &policy));
        std::fs::write(&path, "{\"seq\":1,\"a\":\"0123456789\"}\n".repeat(11)).unwrap();
        assert!(over(&path, &policy));
        let long = format!("{{\"a\":\"{}\"}}\n", "x".repeat(1200));
        std::fs::write(&path, long).unwrap();
        assert!(over(&path, &policy));
    }

    #[test]
    fn the_newest_of_a_list_are_its_end() {
        assert_eq!(newest(vec![1, 2, 3, 4], 2), [3, 4]);
        assert_eq!(newest(vec![1, 2], 5), [1, 2]);
        assert!(newest(vec![1], 0).is_empty());
    }
}
