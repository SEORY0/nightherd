//! What a bot is told at its next turn about earlier messages: that the
//! person edited or deleted one that the bot had read, or reacted 👎 to
//! something the bot said; and that a fact was taken out of memory (see
//! `memory`), which the bot is not to use any more. None of these begins a
//! turn; they stand in the context of the next one ("Since last turn: ...").
//!
//! `<home>/.state/since/<bot>.jsonl` has one line for each thing still to be
//! told. A line names the entry it is about and never what was said: the
//! words are read when the bot is told, so nothing that was deleted since is
//! kept here. It is small, and replaced whole on every change.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::PathBuf;

use crate::files::write_atomic;
use crate::paths::BotHome;
use crate::store::create_private_dir;

/// More than this is not kept for one bot: the oldest go first.
pub const MAX_NOTES: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// The person changed a message that the bot had read.
    Edited,
    /// The person deleted such a message.
    Deleted,
    /// The person reacted 👎 to something the bot said or showed.
    Disliked,
    /// Another bot is done with a job that this one handed over (see
    /// `service::collab`). `entry` is the result in this bot's own log, which
    /// the person was shown and the bot was not given.
    HandedBack,
    /// A fact was forgotten. `conv` is [`MEMORY`] and `entry` the fact's id:
    /// what it said is gone, and is not kept here either.
    Forgotten,
}

/// What a note about memory has for its conversation.
pub const MEMORY: &str = "memory";

/// One thing to tell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub what: What,
    /// The conversation and the entry it is about.
    pub conv: String,
    pub entry: String,
    /// When that entry was written.
    pub at: String,
    /// The message whose turn was told of it. Once that message is
    /// delivered the note is done with; until then it is told again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told_with: Option<String>,
}

impl Note {
    fn about(&self, conv: &str, entry: &str) -> bool {
        self.conv == conv && self.entry == entry
    }
}

/// Where the notes for `bot` are kept.
pub fn path(home: &BotHome, bot: &str) -> PathBuf {
    let since = home.state_dir().join("since");
    since.join(format!("{bot}.jsonl"))
}

/// The notes for `bot`, oldest first. A line that cannot be read is passed over.
pub fn load(home: &BotHome, bot: &str) -> Vec<Note> {
    let text = fs::read_to_string(path(home, bot)).unwrap_or_default();
    let lines = text.lines().filter(|line| !line.trim().is_empty());
    lines
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

pub fn save(home: &BotHome, bot: &str, notes: &[Note]) -> io::Result<()> {
    let path = path(home, bot);
    if notes.is_empty() {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let mut text = String::new();
    for note in notes {
        text.push_str(&serde_json::to_string(note)?);
        text.push('\n');
    }
    write_atomic(&path, text.as_bytes())
}

/// Adds a note to those there are. One entry is told of once: a newer edit
/// takes the place of an older one, and a deletion that of every edit and
/// reaction, since there is nothing left to say of them.
pub fn add(notes: &mut Vec<Note>, note: Note) {
    notes.retain(|known| {
        let same = known.about(&note.conv, &note.entry);
        !(same && (known.what == note.what || note.what == What::Deleted))
    });
    notes.push(note);
    let over = notes.len().saturating_sub(MAX_NOTES);
    notes.drain(..over);
}

/// Takes back a note that was not told yet: the reaction was removed again.
pub fn remove(notes: &mut Vec<Note>, what: What, conv: &str, entry: &str) {
    notes.retain(|known| !(known.what == what && known.about(conv, entry)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(what: What, entry: &str) -> Note {
        Note {
            what,
            conv: "bot:ada".into(),
            entry: entry.into(),
            at: "2026-12-22T00:00:00.000Z".into(),
            told_with: None,
        }
    }

    #[test]
    fn an_entry_is_told_of_once_and_a_deletion_ends_the_rest() {
        let mut notes = Vec::new();
        add(&mut notes, note(What::Edited, "m-1"));
        add(&mut notes, note(What::Disliked, "e-2"));
        add(&mut notes, note(What::Edited, "m-1"));
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[1].what, What::Edited);
        add(&mut notes, note(What::Deleted, "m-1"));
        let whats: Vec<_> = notes.iter().map(|note| note.what).collect();
        assert_eq!(whats, [What::Disliked, What::Deleted]);
        remove(&mut notes, What::Disliked, "bot:ada", "e-2");
        assert_eq!(notes.len(), 1);
        for n in 0..MAX_NOTES + 5 {
            add(&mut notes, note(What::Disliked, &format!("e-{n}")));
        }
        assert_eq!(notes.len(), MAX_NOTES);
    }

    #[test]
    fn notes_are_kept_and_gone_when_there_are_none() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        assert!(load(&home, "ada").is_empty());
        let notes = vec![note(What::Edited, "m-1"), note(What::Deleted, "m-2")];
        save(&home, "ada", &notes).unwrap();
        assert_eq!(load(&home, "ada"), notes);
        save(&home, "ada", &[]).unwrap();
        assert!(!path(&home, "ada").exists());
    }
}
