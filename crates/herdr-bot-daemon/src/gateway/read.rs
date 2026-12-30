//! How far the person has read each conversation, in
//! `<home>/.state/read.json`, so that what was read on the phone is read
//! on the desktop too.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use super::{load, save};
use crate::paths::BotHome;
use crate::time;

const FILE: &str = "read.json";
/// Far more than there are conversations.
const MAX_CONVS: usize = 4096;
const MAX_CONV_BYTES: usize = 160;

/// Up to which entry of a conversation the person has read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadCursor {
    /// The `seq` of the last entry that was read.
    pub cursor: u64,
    pub updated_at: String,
}

pub struct ReadCursors {
    path: PathBuf,
    all: Mutex<BTreeMap<String, ReadCursor>>,
}

impl ReadCursors {
    pub fn open(home: &BotHome) -> io::Result<Self> {
        let path = home.state_dir().join(FILE);
        let all = load(&path)?;
        Ok(Self {
            path,
            all: Mutex::new(all),
        })
    }

    /// Every conversation that something was read in, by its name.
    pub fn get_all(&self) -> BTreeMap<String, ReadCursor> {
        self.all.lock().unwrap().clone()
    }

    pub fn get(&self, conv: &str) -> Option<ReadCursor> {
        self.all.lock().unwrap().get(conv).cloned()
    }

    /// Notes that `conv` was read up to `cursor`. Reading never goes
    /// backwards: an older place from a device that was behind changes
    /// nothing. Returns where it stands now.
    pub fn set(&self, conv: &str, cursor: u64, now: u64) -> io::Result<ReadCursor> {
        self.put(conv, cursor, now, false)
    }

    /// The same for a place that the person chose, such as "unread from
    /// here": it may be further back.
    pub fn set_exactly(&self, conv: &str, cursor: u64, now: u64) -> io::Result<ReadCursor> {
        self.put(conv, cursor, now, true)
    }

    fn put(&self, conv: &str, cursor: u64, now: u64, back: bool) -> io::Result<ReadCursor> {
        validate_conv(conv)?;
        let mut all = self.all.lock().unwrap();
        let before = all.get(conv).cloned();
        match &before {
            Some(known) if known.cursor == cursor || (known.cursor > cursor && !back) => {
                return Ok(known.clone());
            }
            None if all.len() >= MAX_CONVS => {
                let error = format!("{MAX_CONVS} conversations are followed already");
                return Err(io::Error::new(io::ErrorKind::InvalidInput, error));
            }
            _ => {}
        }
        let read = ReadCursor {
            cursor,
            updated_at: time::rfc3339(now),
        };
        all.insert(conv.to_owned(), read.clone());
        if let Err(e) = save(&self.path, &*all) {
            // As it was, so that memory and file say the same.
            match before {
                Some(before) => all.insert(conv.to_owned(), before),
                None => all.remove(conv),
            };
            return Err(e);
        }
        Ok(read)
    }

    /// A conversation that is gone is followed no more.
    pub fn forget(&self, conv: &str) -> io::Result<()> {
        let mut all = self.all.lock().unwrap();
        match all.remove(conv) {
            Some(_) => save(&self.path, &*all),
            None => Ok(()),
        }
    }
}

/// `bot:<id>` or `room:<id>`, as the timeline names conversations.
fn validate_conv(conv: &str) -> io::Result<()> {
    let id = conv
        .strip_prefix("bot:")
        .or_else(|| conv.strip_prefix("room:"));
    let fine = |id: &str| {
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    };
    match id.is_some_and(fine) && conv.len() <= MAX_CONV_BYTES {
        true => Ok(()),
        false => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("no conversation {conv:?}: it is bot:<id> or room:<id>"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_goes_forward_and_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let read = ReadCursors::open(&home).unwrap();
        assert!(read.get_all().is_empty());
        assert_eq!(read.set("bot:ada", 7, 1_000).unwrap().cursor, 7);
        assert_eq!(read.set("room:r-1", 2, 2_000).unwrap().cursor, 2);
        // A device that was behind does not make anything unread.
        let kept = read.set("bot:ada", 3, 3_000).unwrap();
        assert_eq!(
            (kept.cursor, kept.updated_at.as_str()),
            (7, time::rfc3339(1_000).as_str())
        );
        assert_eq!(
            read.set("bot:ada", 9, 4_000).unwrap().updated_at,
            time::rfc3339(4_000)
        );
        // The person can.
        assert_eq!(read.set_exactly("bot:ada", 4, 5_000).unwrap().cursor, 4);

        let again = ReadCursors::open(&home).unwrap();
        let all = again.get_all();
        assert_eq!(all.keys().collect::<Vec<_>>(), ["bot:ada", "room:r-1"]);
        assert_eq!((all["bot:ada"].cursor, all["room:r-1"].cursor), (4, 2));
        assert_eq!(again.get("bot:bob"), None);
        again.forget("room:r-1").unwrap();
        again.forget("room:r-1").unwrap();
        assert_eq!(ReadCursors::open(&home).unwrap().get_all().len(), 1);
        for conv in [
            "",
            "ada",
            "bot:",
            "dm:ada",
            "bot:a/b",
            "bot:../x",
            &format!("bot:{}", "a".repeat(200)),
        ] {
            assert!(again.set(conv, 1, 6_000).is_err(), "{conv}");
        }
        let text = std::fs::read_to_string(home.state_dir().join(FILE)).unwrap();
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            file,
            serde_json::json!({ "bot:ada": { "cursor": 4, "updated_at": time::rfc3339(5_000) } })
        );
    }
}
