//! The timeline of each conversation: what a chat shows, in the order it
//! happened, in `<home>/.state/timeline/<conversation>.jsonl`.
//!
//! A conversation is `bot:<id>` (the person and one bot) or `room:<id>`. Its
//! file is `bot-<id>.jsonl` or `room-<id>.jsonl`: a colon cannot be in the name
//! of a file on Windows.
//!
//! The store (see `store`) stays the queue and what routines, channels and
//! other bots read. The timeline is the view of it for the person, with what
//! the store never had: each text a bot wrote between its tools, the tools it
//! used, what it asked to be allowed, and how each turn ended. Every line of a
//! bot's log is mirrored here as it is written ([`Timeline::mirror`]); a log
//! from before there were timelines, or lines that a crash kept from being
//! mirrored, are caught up on when the store opens.
//!
//! A line is an entry, or an update of one: something that changed about an
//! entry later, such as a tool that finished. Reading folds the updates into
//! their entries. Every line has a `seq` that rises by one.
//!
//! Lines are not synced one by one: the timeline can be made again from the
//! store, except for what only it has. A line cut short by a crash is dropped.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::compact::{self, Policy, Trimmed};
use crate::events::Events;
use crate::files::{read_lines, write_atomic, write_copy};
use crate::guard;
use crate::mentions::USER;
use crate::paths::validate_bot_id;
use crate::rooms::RoomMessage;
use crate::store::{self, Event, HistoryEntry, Message, State, create_private_dir};
use crate::vault;

/// What a tool was called with is cut after this much, and what it returned.
pub const MAX_TOOL_INPUT_BYTES: usize = 4 * 1024;
pub const MAX_TOOL_OUTPUT_BYTES: usize = 8 * 1024;
/// What a bot asks to be allowed is shown in full, up to this.
pub const MAX_APPROVAL_BYTES: usize = 16 * 1024;
/// So many different reactions an entry can have.
pub const MAX_REACTIONS: usize = 12;

/// What an update of an entry is told as, when it is more than `update`:
/// the event has this type, and is otherwise as `update` is.
pub const EDITED: &str = "edited";
pub const DELETED: &str = "deleted";
pub const REACTION_ADDED: &str = "reaction_added";
pub const REACTION_REMOVED: &str = "reaction_removed";
pub const CARD_UPDATED: &str = "card_updated";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Something somebody said: `body.text`.
    Text,
    /// A tool that a bot used.
    Tool,
    /// Files or images that a bot put into the chat: `body.attachments`.
    Attachment,
    /// A structured summary that a bot shows: `body.card` (see `cards`).
    Card,
    /// A bot asks to be allowed something.
    Approval,
    /// A question with answers to pick from.
    Choice,
    /// Something a bot prepared to go out, which only the person sends.
    Draft,
    /// What the daemon says: notices, and how each turn ended.
    System,
}

/// One thing in a conversation, with all that changed about it since.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Rises by one per line of the conversation's file, so with gaps
    /// between entries where updates are.
    pub seq: u64,
    pub id: String,
    pub conv: String,
    pub at: String,
    /// `user`, `bot:<id>`, `system`, `task:<id>`, `routine:<id>` or `channel:<sender>`.
    pub author: String,
    pub kind: Kind,
    /// The turn it belongs to: the id of the message that began it.
    pub turn: Option<String>,
    /// The id of the entry it answers.
    pub reply_to: Option<String>,
    pub body: Value,
    /// When it last changed, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// A new entry. Without an `id` it is `e-<seq>`.
#[derive(Clone, Debug)]
pub struct NewEntry {
    pub id: Option<String>,
    pub author: String,
    pub kind: Kind,
    pub turn: Option<String>,
    pub reply_to: Option<String>,
    pub body: Value,
}

/// How an answer that is recorded in the store shows in the timeline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Shows {
    /// As an entry of its own.
    #[default]
    Bubble,
    /// It is this entry, which is there already: a text that a session wrote.
    Entry(String),
    /// Not at all: the end of its turn says what there is to say.
    Nothing,
}

/// A message of the store as it stood before a change: its state and its last error.
pub type Was = (State, Option<String>);

pub struct Timeline {
    dir: PathBuf,
    events: Arc<Events>,
    state: Mutex<Index>,
    /// While old lines are caught up on, nobody is told of each.
    quiet: AtomicBool,
}

#[derive(Default)]
struct Index {
    convs: HashMap<String, Conv>,
    /// Up to which `seq` the person has seen each conversation. Read when first asked for.
    seen: Option<BTreeMap<String, u64>>,
}

/// What is known of a conversation without reading its file again.
#[derive(Clone, Copy, Default)]
struct Conv {
    next_seq: u64,
    /// The `seq` in the store's log, or the room's, of the last line that is mirrored here.
    mirrored: u64,
    /// The `seq` of the last thing that was said to the person.
    last_said: u64,
}

/// `bot:<id>`.
pub fn bot_conv(bot: &str) -> String {
    format!("bot:{bot}")
}

/// `room:<id>`.
pub fn room_conv(room: &str) -> String {
    format!("room:{room}")
}

/// The id of the entry that a message of the store is.
pub fn message_entry(message_id: &str) -> String {
    format!("m-{message_id}")
}

/// The start of a text, cut between characters, and whether it was cut.
pub fn clip(text: &str, most: usize) -> (String, bool) {
    if text.len() <= most {
        return (text.to_owned(), false);
    }
    (format!("{}…", &text[..text.floor_char_boundary(most)]), true)
}

/// A value as it is if it is small, else the start of it as text, and whether it was cut.
pub fn clip_value(value: &Value, most: usize) -> (Value, bool) {
    if let Value::String(text) = value {
        let (text, cut) = clip(text, most);
        return (json!(text), cut);
    }
    let text = value.to_string();
    if text.len() <= most {
        return (value.clone(), false);
    }
    (json!(clip(&text, most).0), true)
}

/// Takes out of what an entry says everything that looks like a secret
/// (`guard::mask`) and every value this process had from the vault. The
/// store's own copy, which the bot reads, is not changed.
pub fn hide_secrets(body: &mut Value) {
    guard::mask_value(body);
    hide_known(body);
}

fn hide_known(value: &mut Value) {
    match value {
        Value::String(text) => {
            let hidden = vault::hide(text);
            if hidden != *text {
                *text = hidden;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(hide_known),
        Value::Object(fields) => fields.values_mut().for_each(hide_known),
        _ => {}
    }
}

/// What of an entry's body is what it said: gone when it is deleted.
const SAID: [&str; 3] = ["text", "attachments", "card"];

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Whether an entry is something said to the person, which they may not have seen yet.
fn said(conv: &str, author: &str, kind: Kind, body: &Value) -> bool {
    let theirs = match conv.strip_prefix("room:") {
        Some(_) => author != USER,
        // What the bot of this conversation says, not what others say to it.
        // What is shown to the person here for somebody else is theirs to
        // see as well: what a subagent or another bot asks, and what came
        // of a job that was handed over.
        None => {
            let own = author == conv && body.get("to").is_none();
            let asked = author != USER && matches!(kind, Kind::Choice | Kind::Approval);
            let handed = body["source"] == "handoff"
                || (body["hand_off"] == true && body["source"] == "answer");
            own || asked || handed
        }
    };
    theirs && matches!(kind, Kind::Text | Kind::Attachment | Kind::Card | Kind::Choice | Kind::Approval | Kind::Draft)
}

/// Whether an entry still waits for somebody, so that it stays however old
/// it is: a message that is not delivered, a tool that runs, an approval, a
/// question, a draft or a handover of a browser that nobody decided yet.
fn waits(entry: &Entry) -> bool {
    let body = &entry.body;
    let state = |value: &Value, waiting: &[&str]| value.as_str().is_some_and(|state| waiting.contains(&state));
    state(&body["delivery"], &["queued", "delivering"])
        || state(&body["status"], &["running"])
        || state(&body["state"], &["pending", "open", "waiting", "sending", "unsure"])
        || state(&body["browser_handover"]["state"], &["waiting"])
}

impl Timeline {
    pub fn open(dir: PathBuf, events: Arc<Events>) -> Self {
        Self {
            dir,
            events,
            state: Mutex::default(),
            quiet: AtomicBool::new(false),
        }
    }

    pub fn events(&self) -> &Arc<Events> {
        &self.events
    }

    /// From now on, or no longer, entries are written without an event for each.
    pub fn quiet(&self, quiet: bool) {
        self.quiet.store(quiet, Ordering::Relaxed);
    }

    /// The conversation's file. Only `bot:<id>` and `room:<id>` are conversations.
    fn path(&self, conv: &str) -> io::Result<PathBuf> {
        let (kind, id) = conv.split_once(':').unwrap_or((conv, ""));
        if !["bot", "room"].contains(&kind) || validate_bot_id(id).is_err() {
            return Err(invalid(format!(
                "no conversation {conv:?}: it is bot:<id> or room:<id>"
            )));
        }
        Ok(self.dir.join(format!("{kind}-{id}.jsonl")))
    }

    /// What is known of the conversation, read from its file the first time.
    fn conv<'a>(&self, index: &'a mut Index, conv: &str) -> io::Result<&'a mut Conv> {
        if !index.convs.contains_key(conv) {
            let mut known = Conv {
                next_seq: 1,
                ..Conv::default()
            };
            read_lines(&self.path(conv)?, |line| {
                let line: Value = serde_json::from_slice(line)?;
                let seq = line["seq"].as_u64().unwrap_or_default();
                known.next_seq = known.next_seq.max(seq + 1);
                known.mirrored = known.mirrored.max(line["src"].as_u64().unwrap_or_default());
                // The marker of a compaction: what was said last may be in the part that went.
                known.last_said = known.last_said.max(line["compacted"]["last_said"].as_u64().unwrap_or_default());
                if line.get("id").is_some() {
                    let entry: Entry = serde_json::from_value(line)?;
                    if said(conv, &entry.author, entry.kind, &entry.body) {
                        known.last_said = seq;
                    }
                }
                Ok(())
            })?;
            index.convs.insert(conv.to_owned(), known);
        }
        Ok(index.convs.get_mut(conv).expect("just put there"))
    }

    fn write(&self, conv: &str, line: &Value) -> io::Result<()> {
        create_private_dir(&self.dir)?;
        let path = self.path(conv)?;
        let mut file = fs::OpenOptions::new().create(true).append(true).open(path)?;
        let before = file.metadata()?.len();
        let line = format!("{line}\n");
        if let Err(e) = file.write_all(line.as_bytes()) {
            let _ = file.set_len(before);
            return Err(e);
        }
        Ok(())
    }

    fn tell(&self, conv: &str, kind: &str, at: &str, fields: Value) {
        if !self.quiet.load(Ordering::Relaxed) {
            self.events.emit(conv, kind, at, fields);
        }
    }

    /// Adds an entry to the conversation, and tells whoever follows it.
    pub fn append(&self, conv: &str, new: NewEntry, at: &str) -> io::Result<Entry> {
        self.append_from(conv, new, at, None)
    }

    fn append_from(
        &self,
        conv: &str,
        new: NewEntry,
        at: &str,
        src: Option<u64>,
    ) -> io::Result<Entry> {
        // What a chat shows has no secrets in it, whoever wrote them.
        let mut body = new.body;
        hide_secrets(&mut body);
        let new = NewEntry { body, ..new };
        let mut index = self.state.lock().unwrap();
        let known = self.conv(&mut index, conv)?;
        let seq = known.next_seq;
        let entry = Entry {
            seq,
            id: new.id.unwrap_or_else(|| format!("e-{seq}")),
            conv: conv.to_owned(),
            at: at.to_owned(),
            author: new.author,
            kind: new.kind,
            turn: new.turn,
            reply_to: new.reply_to,
            body: new.body,
            updated_at: None,
        };
        let mut line = serde_json::to_value(&entry)?;
        if let Some(src) = src {
            line["src"] = json!(src);
        }
        self.write(conv, &line)?;
        known.next_seq = seq + 1;
        known.mirrored = known.mirrored.max(src.unwrap_or_default());
        if said(conv, &entry.author, entry.kind, &entry.body) {
            known.last_said = seq;
        }
        // Under the lock, so that events come in the order of the lines.
        self.tell(conv, "entry", at, json!({ "entry": entry }));
        Ok(entry)
    }

    /// Changes an entry: the keys of `patch` replace those of its body.
    pub fn update(&self, conv: &str, id: &str, patch: Value, at: &str) -> io::Result<()> {
        self.update_from(conv, id, patch, at, None, None)
    }

    /// The same, told as an event of its own `kind` ([`EDITED`], [`CARD_UPDATED`]...)
    /// instead of `update`, with the fields of `more` beside what changed.
    pub fn change(&self, conv: &str, id: &str, patch: Value, at: &str, kind: &str, more: Value) -> io::Result<()> {
        self.update_from(conv, id, patch, at, None, Some((kind, more)))
    }

    fn update_from(
        &self,
        conv: &str,
        id: &str,
        patch: Value,
        at: &str,
        src: Option<u64>,
        told: Option<(&str, Value)>,
    ) -> io::Result<()> {
        let mut index = self.state.lock().unwrap();
        self.update_locked(&mut index, conv, id, patch, at, src, told)
    }

    #[allow(clippy::too_many_arguments)]
    fn update_locked(
        &self,
        index: &mut Index,
        conv: &str,
        id: &str,
        mut patch: Value,
        at: &str,
        src: Option<u64>,
        told: Option<(&str, Value)>,
    ) -> io::Result<()> {
        hide_secrets(&mut patch);
        let known = self.conv(index, conv)?;
        let seq = known.next_seq;
        let mut line = json!({ "seq": seq, "update": id, "at": at, "body": patch });
        if let Some(src) = src {
            line["src"] = json!(src);
        }
        if let Some((kind, _)) = &told {
            line["type"] = json!(kind);
        }
        self.write(conv, &line)?;
        known.next_seq = seq + 1;
        known.mirrored = known.mirrored.max(src.unwrap_or_default());
        let mut fields = json!({ "id": id, "seq": seq, "body": line["body"] });
        let kind = match told {
            Some((kind, Value::Object(more))) => {
                fields.as_object_mut().expect("an object").extend(more);
                kind
            }
            Some((kind, _)) => kind,
            None => "update",
        };
        self.tell(conv, kind, at, fields);
        Ok(())
    }

    /// Notes that a line of the store is mirrored though it shows as nothing.
    fn mark(&self, conv: &str, src: u64) -> io::Result<()> {
        let mut index = self.state.lock().unwrap();
        let known = self.conv(&mut index, conv)?;
        let seq = known.next_seq;
        self.write(conv, &json!({ "seq": seq, "mark": true, "src": src }))?;
        known.next_seq = seq + 1;
        known.mirrored = known.mirrored.max(src);
        Ok(())
    }

    /// All entries of the conversation with their updates folded in, oldest first.
    pub fn entries(&self, conv: &str) -> io::Result<Vec<Entry>> {
        // Held, so that no line is half written while it is read.
        let _index = self.state.lock().unwrap();
        self.read(conv)
    }

    /// One entry as it is now. None if the conversation has none of that id.
    pub fn get(&self, conv: &str, id: &str) -> io::Result<Option<Entry>> {
        Ok(self.entries(conv)?.into_iter().rfind(|entry| entry.id == id))
    }

    /// Reads the conversation's file. With the lock held.
    fn read(&self, conv: &str) -> io::Result<Vec<Entry>> {
        let mut entries: Vec<Entry> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        read_lines(&self.path(conv)?, |line| {
            let line: Value = serde_json::from_slice(line)?;
            if let Some(id) = line["update"].as_str() {
                let Some(entry) = places.get(id).map(|place| &mut entries[*place]) else {
                    return Ok(());
                };
                if let (Some(body), Some(patch)) = (entry.body.as_object_mut(), line["body"].as_object()) {
                    body.extend(patch.clone());
                }
                entry.updated_at = line["at"].as_str().map(str::to_owned);
            } else if line.get("id").is_some() {
                let entry: Entry = serde_json::from_value(line)?;
                places.insert(entry.id.clone(), entries.len());
                entries.push(entry);
            }
            Ok(())
        })?;
        // What was deleted says nothing, whatever a line still has of it.
        for entry in &mut entries {
            if let Some(body) = entry.body.as_object_mut().filter(|body| body.get("deleted") == Some(&json!(true))) {
                SAID.iter().for_each(|key| drop(body.remove(*key)));
            }
        }
        Ok(entries)
    }

    /// The newest `limit` entries with `seq` below `before`, oldest first.
    pub fn list(&self, conv: &str, limit: usize, before: Option<u64>) -> io::Result<Vec<Entry>> {
        let mut entries = self.entries(conv)?;
        entries.retain(|entry| before.is_none_or(|before| entry.seq < before));
        entries.drain(..entries.len().saturating_sub(limit));
        Ok(entries)
    }

    /// `by` (`user` or `bot:<id>`) puts `emoji` on an entry, or with `on`
    /// false takes it off again. The entry keeps who reacted with what in
    /// `body.reactions`: `[{"emoji": ..., "by": [...]}]`, in the order they
    /// came. Returns the entry as it was, and whether anything changed.
    /// Nothing that was deleted or that the daemon itself said takes one.
    pub fn react(&self, conv: &str, id: &str, emoji: &str, by: &str, on: bool, at: &str) -> io::Result<(Entry, bool)> {
        let mut index = self.state.lock().unwrap();
        let entry = self.read(conv)?.into_iter().rfind(|entry| entry.id == id);
        let Some(entry) = entry else {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("no entry {id:?} in {conv}")));
        };
        if matches!(entry.kind, Kind::System | Kind::Tool | Kind::Approval) || entry.body["deleted"] == true {
            return Err(invalid("only what somebody said or showed takes a reaction, and nothing that was deleted".into()));
        }
        let mut reactions = entry.body["reactions"].as_array().cloned().unwrap_or_default();
        let place = reactions.iter().position(|reaction| reaction["emoji"] == emoji);
        let mut who: Vec<Value> = place.and_then(|place| reactions[place]["by"].as_array().cloned()).unwrap_or_default();
        let has = who.iter().any(|one| one == by);
        if has == on {
            return Ok((entry, false));
        }
        match on {
            true => who.push(json!(by)),
            false => who.retain(|one| one != by),
        }
        match (place, who.is_empty()) {
            (Some(place), true) => drop(reactions.remove(place)),
            (Some(place), false) => reactions[place]["by"] = json!(who),
            (None, _) if reactions.len() >= MAX_REACTIONS => {
                return Err(invalid(format!("an entry can have at most {MAX_REACTIONS} different reactions")));
            }
            (None, _) => reactions.push(json!({ "emoji": emoji, "by": who })),
        }
        let kind = if on { REACTION_ADDED } else { REACTION_REMOVED };
        let more = json!({ "emoji": emoji, "by": by });
        self.update_locked(&mut index, conv, id, json!({ "reactions": reactions }), at, None, Some((kind, more)))?;
        Ok((entry, true))
    }

    /// Takes what an entry said out of the conversation's file and out of
    /// the events that are still kept: the person deleted it. Its line and
    /// the lines that changed it stay, without their text, files and card.
    pub fn scrub(&self, conv: &str, id: &str) -> io::Result<()> {
        let _index = self.state.lock().unwrap();
        let path = self.path(conv)?;
        // Each line as it is, except those of this entry.
        let mut lines: Vec<u8> = Vec::new();
        let mut found = false;
        read_lines(&path, |raw| {
            let mut line: Value = match serde_json::from_slice(raw) {
                Ok(line) => line,
                Err(e) => {
                    lines.extend_from_slice(raw);
                    return Err(e);
                }
            };
            let named = line["id"] == id || line["update"] == id;
            let said = match (named, line["body"].as_object_mut()) {
                (true, Some(body)) => SAID.iter().filter(|key| body.remove(**key).is_some()).count() > 0,
                _ => false,
            };
            match said {
                true => lines.extend_from_slice(format!("{line}\n").as_bytes()),
                false => lines.extend_from_slice(raw),
            }
            found |= said;
            Ok(())
        })?;
        if found {
            write_atomic(&path, &lines)?;
        }
        self.events.redact(conv, id, &SAID);
        Ok(())
    }

    /// Makes the conversation's file shorter (see `compact`): every update is
    /// folded into its entry, and entries that are older than the policy
    /// keeps, and wait for nobody, go. A first line says what went, and
    /// keeps the numbers that the lines after it go on from. With `force`
    /// also a file that is not over the policy's limits. None when there was
    /// nothing to do. Nobody is told: what a chat has loaded stays as it is.
    pub fn compact(&self, conv: &str, now: u64, policy: &Policy, force: bool) -> io::Result<Option<Trimmed>> {
        let mut index = self.state.lock().unwrap();
        let path = self.path(conv)?;
        if !path.exists() || !(force || compact::over(&path, policy)) {
            return Ok(None);
        }
        let known = *self.conv(&mut index, conv)?;
        let (bytes_before, lines_before) = compact::measure(&path)?;
        // Each entry as it is now, with the store's line that it mirrors.
        let mut entries: Vec<(Entry, Option<u64>)> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        let (mut mirrored, mut before, mut folded) = (known.mirrored, Value::Null, 0u64);
        read_lines(&path, |raw| {
            let line: Value = serde_json::from_slice(raw)?;
            mirrored = mirrored.max(line["src"].as_u64().unwrap_or_default());
            if line.get("compacted").is_some() {
                before = line["compacted"].clone();
            } else if let Some(id) = line["update"].as_str() {
                folded += 1;
                let Some((entry, _)) = places.get(id).map(|place| &mut entries[*place]) else {
                    return Ok(());
                };
                if let (Some(body), Some(patch)) = (entry.body.as_object_mut(), line["body"].as_object()) {
                    body.extend(patch.clone());
                }
                entry.updated_at = line["at"].as_str().map(str::to_owned);
            } else if line.get("id").is_some() {
                let src = line["src"].as_u64();
                let entry: Entry = serde_json::from_value(line)?;
                places.insert(entry.id.clone(), entries.len());
                entries.push((entry, src));
            } else {
                // A mark of a line that shows as nothing: the marker keeps how far the store is mirrored.
                folded += 1;
            }
            Ok(())
        })?;
        for (entry, _) in &mut entries {
            if let Some(body) = entry.body.as_object_mut().filter(|body| body.get("deleted") == Some(&json!(true))) {
                SAID.iter().for_each(|key| drop(body.remove(*key)));
            }
        }
        let cutoff = now.saturating_sub(policy.keep_ms);
        let newest = entries.len().saturating_sub(policy.keep_entries);
        let recent = |entry: &Entry| {
            let at = entry.updated_at.as_deref().unwrap_or(&entry.at);
            // What does not say when it was is not taken for old.
            crate::time::parse(at).is_none_or(|at| at >= cutoff)
        };
        let (mut kept, mut gone): (Vec<_>, Vec<_>) = (Vec::new(), Vec::new());
        for (place, (entry, src)) in entries.into_iter().enumerate() {
            match place >= newest || recent(&entry) || waits(&entry) {
                true => kept.push((entry, src)),
                false => gone.push(entry),
            }
        }
        if gone.is_empty() && folded == 0 {
            return Ok(None);
        }
        let total = before["trimmed_total"].as_u64().unwrap_or_default() + gone.len() as u64;
        let first_at = before["first_at"].as_str().or(gone.first().map(|entry| entry.at.as_str()));
        let through = gone.iter().max_by_key(|entry| entry.seq);
        let marker = json!({
            "seq": known.next_seq.saturating_sub(1),
            "src": mirrored,
            "compacted": {
                "at": crate::time::rfc3339(now),
                "trimmed": gone.len(),
                "trimmed_total": total,
                "first_at": first_at,
                "through_at": through.map(|entry| entry.at.as_str()).or(before["through_at"].as_str()),
                "through_seq": through.map(|entry| entry.seq).or(before["through_seq"].as_u64()),
                "last_said": known.last_said,
            },
        });
        let mut text = format!("{marker}\n").into_bytes();
        for (entry, src) in &kept {
            let mut line = serde_json::to_value(entry)?;
            if let Some(src) = src {
                line["src"] = json!(src);
            }
            text.extend_from_slice(format!("{line}\n").as_bytes());
        }
        write_atomic(&path, &text)?;
        Ok(Some(Trimmed {
            log: "timeline",
            id: conv.to_owned(),
            bytes_before,
            bytes_after: text.len() as u64,
            lines_before,
            lines_after: kept.len() as u64 + 1,
            trimmed: gone.len() as u64,
        }))
    }

    /// What the marker of the last compaction says of the part that went:
    /// `trimmed_total`, `first_at`, `through_at`. Null for a file that never was compacted.
    pub fn compacted(&self, conv: &str) -> Value {
        let _index = self.state.lock().unwrap();
        let mut found = Value::Null;
        let Ok(path) = self.path(conv) else { return found };
        let _ = read_lines(&path, |raw| {
            let line: Value = serde_json::from_slice(raw)?;
            if line.get("compacted").is_some() {
                found = line["compacted"].clone();
            }
            Ok(())
        });
        found
    }

    /// How long the conversation's file is and when it last changed: for
    /// what is derived from it (see `search`), to know whether to read it again.
    pub fn stamp(&self, conv: &str) -> (u64, Option<std::time::SystemTime>) {
        let known = self.path(conv).and_then(fs::metadata);
        known.map_or((0, None), |known| (known.len(), known.modified().ok()))
    }

    /// Whether the conversation has a file.
    pub fn exists(&self, conv: &str) -> bool {
        self.path(conv).is_ok_and(|path| path.exists())
    }

    /// The `seq` in the store's log of the last line that is mirrored.
    pub fn mirrored(&self, conv: &str) -> u64 {
        let mut index = self.state.lock().unwrap();
        self.conv(&mut index, conv).map_or(0, |known| known.mirrored)
    }

    /// Removes the conversation with all that is known of it.
    pub fn remove(&self, conv: &str) -> io::Result<()> {
        let mut index = self.state.lock().unwrap();
        index.convs.remove(conv);
        self.events.forget(conv);
        if self.seen_mut(&mut index).remove(conv).is_some() {
            self.save_seen(&index);
        }
        match fs::remove_file(self.path(conv)?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    // What the person has seen

    fn seen_path(&self) -> PathBuf {
        self.dir.join("seen.json")
    }

    fn seen_mut<'a>(&self, index: &'a mut Index) -> &'a mut BTreeMap<String, u64> {
        index.seen.get_or_insert_with(|| {
            let saved = fs::read(self.seen_path()).ok();
            saved
                .and_then(|text| serde_json::from_slice(&text).ok())
                .unwrap_or_default()
        })
    }

    /// Not being able to costs a few marks after a restart, no more.
    fn save_seen(&self, index: &Index) {
        let written = create_private_dir(&self.dir).and_then(|()| {
            let text = serde_json::to_vec_pretty(&index.seen)?;
            write_copy(&self.seen_path(), &text)
        });
        if let Err(e) = written {
            eprintln!("nightherd-botd: cannot note what was seen: {e}");
        }
    }

    /// The person has seen the conversation up to `seq`, or to its end. It
    /// never goes back. Returns the mark as it is now.
    pub fn see(&self, conv: &str, seq: Option<u64>, at: &str) -> io::Result<u64> {
        let mut index = self.state.lock().unwrap();
        let end = self.conv(&mut index, conv)?.next_seq - 1;
        let seq = seq.map_or(end, |seq| seq.min(end));
        let seen = self.seen_mut(&mut index);
        let before = seen.get(conv).copied().unwrap_or_default();
        if seq > before {
            seen.insert(conv.to_owned(), seq);
            self.save_seen(&index);
            self.tell(conv, "seen", at, json!({ "seq": seq }));
        }
        Ok(seq.max(before))
    }

    /// For each conversation: up to where it was seen, and the `seq` of the
    /// last thing said to the person in it. More was said than seen where
    /// something is unread.
    pub fn marks(&self, convs: &[String]) -> (BTreeMap<String, u64>, BTreeMap<String, u64>) {
        let mut index = self.state.lock().unwrap();
        let mut last = BTreeMap::new();
        for conv in convs {
            if let Ok(known) = self.conv(&mut index, conv) {
                last.insert(conv.clone(), known.last_said);
            }
        }
        let seen = self.seen_mut(&mut index).clone();
        let seen = seen.into_iter().filter(|(conv, _)| convs.contains(conv));
        (seen.collect(), last)
    }

    // The store's lines

    /// Mirrors one line of a bot's log. `was` is the message as it stood
    /// before, `open` the questions to the person that were open before, and
    /// `shows` how an answer is to show. `via` says how an answer got here:
    /// `hook`, `reply`, `screen` or `session`, and `turn` which turn an answer
    /// is of that does not name the message that began it.
    #[allow(clippy::too_many_arguments)]
    pub fn mirror(
        &self,
        bot: &str,
        entry: &HistoryEntry,
        was: Option<&Was>,
        open: &[String],
        shows: &Shows,
        via: Option<&str>,
        turn: Option<&str>,
    ) -> io::Result<()> {
        let conv = bot_conv(bot);
        let (src, at) = (Some(entry.seq), entry.at.as_str());
        let mut wrote = false;
        for record in records(bot, entry, was, open, shows, via, turn) {
            match record {
                Record::New(new) => drop(self.append_from(&conv, new, at, src)?),
                Record::Update(id, patch) => self.update_from(&conv, &id, patch, at, src, None)?,
                Record::Change(id, patch, kind) => self.update_from(&conv, &id, patch, at, src, Some((kind, Value::Null)))?,
            }
            wrote = true;
        }
        if !wrote {
            self.mark(&conv, entry.seq)?;
        }
        // What the person deleted is not kept in the lines before this one either.
        if entry.event == Event::Deleted {
            self.scrub(&conv, &message_entry(&entry.message.message_id))?;
        }
        Ok(())
    }

    /// Mirrors a message of a room.
    pub fn mirror_room(&self, room: &str, message: &RoomMessage) -> io::Result<()> {
        let author = match message.from.as_str() {
            USER => USER.to_owned(),
            from => bot_conv(from),
        };
        let mut body = json!({ "text": message.text, "source": "room", "hop": message.hop });
        // A bot addresses the person: the chat marks it.
        if message.mentions.user && message.from != USER {
            body["mentions_user"] = json!(true);
        }
        if !message.attachments.is_empty() {
            body["attachments"] = json!(message.attachments);
        }
        if let Some(via) = &message.via {
            body["via"] = json!(via);
        }
        // One that is caught up on after the person changed it.
        for (name, so) in [("edited", message.edited), ("deleted", message.deleted)] {
            if so {
                body[name] = json!(true);
            }
        }
        let new = NewEntry {
            id: Some(message_entry(&message.message_id)),
            author,
            kind: Kind::Text,
            turn: Some(message.turn_id.clone()),
            reply_to: None,
            body,
        };
        let at = message.created_at.as_str();
        self.append_from(&room_conv(room), new, at, Some(message.seq))
            .map(drop)
    }
}

enum Record {
    New(NewEntry),
    Update(String, Value),
    /// An update that is told as an event of its own type.
    Change(String, Value, &'static str),
}

/// Who a message to a bot is from, as the author of its entry.
fn author_of(message: &Message) -> String {
    use store::Kind as K;
    match message.kind {
        K::Message | K::Choice => USER.to_owned(),
        K::Room if message.from == USER => USER.to_owned(),
        K::Dm | K::Question | K::Answer | K::Room => bot_conv(&message.from),
        K::Task => format!("task:{}", message.from),
        K::Routine => format!("routine:{}", message.from),
        K::Channel => format!("channel:{}", message.from),
        K::Reflection | K::Tool | K::Reply | K::Notice => "system".to_owned(),
    }
}

/// The word of a store's kind or state, as it is in JSON.
fn word(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

/// What a line of a bot's log is in its timeline.
/// The room and the text of a room's message as a bot is given it: the
/// daemon writes both into the message as JSON between fences. None for one
/// that reads otherwise.
fn room_message(text: &str) -> Option<(Value, Value)> {
    let (_, rest) = text.split_once("```json\n")?;
    let (given, _) = rest.split_once("\n```")?;
    let given: Value = serde_json::from_str(given).ok()?;
    let (room, said) = (&given["room"]["id"], &given["message"]["text"]);
    (room.is_string() && said.is_string()).then(|| (room.clone(), said.clone()))
}

fn records(
    bot: &str,
    entry: &HistoryEntry,
    was: Option<&Was>,
    open: &[String],
    shows: &Shows,
    via: Option<&str>,
    turn: Option<&str>,
) -> Vec<Record> {
    use store::Kind as K;
    let message = &entry.message;
    let own = bot_conv(bot);
    let mut records = Vec::new();
    match entry.event {
        // The person picked an answer: the question's entry has it from now on.
        Event::Queued if message.kind == K::Choice => {
            let Some(asked) = &message.client_id else {
                return records;
            };
            let picked = message.choice.as_ref().map(|choice| choice.picked.clone());
            let picked = picked.unwrap_or_default();
            let state = if picked.is_empty() { "skipped" } else { "answered" };
            let patch = json!({
                "state": state, "picked": picked, "answer": message.text,
                "answer_id": message.message_id, "delivery": word(&message.state),
            });
            records.push(Record::Update(message_entry(asked), patch));
        }
        Event::Queued => {
            if message.kind == K::Message {
                // They went on in their own words: nothing is open any more.
                for id in open {
                    let patch = json!({ "state": "closed" });
                    records.push(Record::Update(message_entry(id), patch));
                }
            }
            let mut body = Map::new();
            body.insert("text".into(), json!(message.text));
            body.insert("source".into(), word(&message.kind));
            body.insert("delivery".into(), word(&message.state));
            if message.kind == K::Room
                && let Some((room, said)) = room_message(&message.text)
            {
                // What was said there, without what the bot is told around it.
                body.insert("text".into(), said);
                body.insert("room".into(), room);
            }
            if message.from != USER {
                body.insert("from".into(), json!(message.from));
            }
            // A whole job handed over, or what came of one.
            if message.hand_off {
                body.insert("hand_off".into(), json!(true));
            }
            // The files that came with it.
            if !message.attachments.is_empty() {
                body.insert("attachments".into(), json!(message.attachments));
            }
            if message.trail.is_some_and(|trail| trail.outside) || message.kind == K::Channel {
                body.insert("outside".into(), json!(true));
            }
            let continues = message.client_id.as_deref();
            if continues.is_some_and(|key| key.starts_with(CONTINUES)) {
                body.insert("continues".into(), json!(true));
            }
            // A line that is caught up on after the person deleted the message.
            if message.deleted {
                body.insert("deleted".into(), json!(true));
            }
            // The key the person's window gave it: a chat knows by it what it sent itself.
            if let (K::Message, Some(key)) = (message.kind, &message.client_id) {
                body.insert("client_id".into(), json!(key));
            }
            let kind = match message.kind {
                K::Reflection | K::Tool => Kind::System,
                _ => Kind::Text,
            };
            records.push(Record::New(NewEntry {
                id: Some(message_entry(&message.message_id)),
                author: author_of(message),
                kind,
                turn: Some(message.message_id.clone()),
                reply_to: None,
                body: Value::Object(body),
            }));
        }
        // What this bot wrote to another one.
        Event::Sent => records.push(Record::New(NewEntry {
            id: Some(format!("s-{}", message.message_id)),
            author: own,
            kind: Kind::Text,
            turn: None,
            reply_to: None,
            body: match message.hand_off {
                true => json!({ "text": message.text, "source": word(&message.kind), "to": message.bot, "hand_off": true }),
                false => json!({ "text": message.text, "source": word(&message.kind), "to": message.bot }),
            },
        })),
        Event::Replied => {
            // What began the turn, as the answer's record names it.
            let began = message.client_id.as_deref();
            let began = began.and_then(|key| key.split_once(':')).map(|(_, id)| id);
            let began = began.filter(|id| !id.is_empty()).or(turn).map(str::to_owned);
            match message.kind {
                K::Choice => {
                    let choice = message.choice.clone().unwrap_or_default();
                    let mut body = json!({
                        "question": message.text, "options": choice.options,
                        "several": choice.several, "state": "open",
                    });
                    // Asked after something from outside: the person looks twice.
                    if message.trail.is_some_and(|trail| trail.outside) {
                        body["outside"] = json!(true);
                    }
                    // Asked while it works for another bot: where else it shows.
                    if let Some(conv) = &message.relayed_to {
                        body["relayed_to"] = json!(conv);
                    }
                    records.push(Record::New(NewEntry {
                        id: Some(message_entry(&message.message_id)),
                        author: own,
                        kind: Kind::Choice,
                        turn: None,
                        reply_to: None,
                        body,
                    }));
                }
                K::Notice => records.push(Record::New(NewEntry {
                    id: Some(format!("n-{}", message.message_id)),
                    author: "system".into(),
                    kind: Kind::System,
                    turn: None,
                    reply_to: None,
                    body: json!({ "type": "notice", "text": message.text }),
                })),
                // The answer of a room's turn is in the room. A text that
                // the session wrote into this chat says where it went.
                _ if message.room.is_some() => {
                    if let Shows::Entry(id) = shows {
                        let patch = json!({ "reply": message.message_id, "in_room": message.room });
                        records.push(Record::Update(id.clone(), patch));
                    }
                }
                _ => match shows {
                    Shows::Nothing => {}
                    Shows::Entry(id) => {
                        let patch = json!({ "reply": message.message_id });
                        records.push(Record::Update(id.clone(), patch));
                    }
                    Shows::Bubble => {
                        let mut body = Map::new();
                        body.insert("text".into(), json!(message.text));
                        let routine = message.kind == K::Routine;
                        let source = if routine { "routine" } else { "reply" };
                        body.insert("source".into(), json!(source));
                        if message.state == State::Failed {
                            body.insert("failed".into(), json!(true));
                        }
                        if message.screen {
                            body.insert("screen".into(), json!(true));
                        }
                        let via = if message.screen { Some("screen") } else { via };
                        if let Some(via) = via {
                            body.insert("via".into(), json!(via));
                        }
                        records.push(Record::New(NewEntry {
                            id: Some(format!("r-{}", message.message_id)),
                            author: own,
                            kind: Kind::Text,
                            reply_to: began.as_deref().map(message_entry),
                            turn: began,
                            body: Value::Object(body),
                        }));
                    }
                },
            }
        }
        // The person changed what they wrote. A room's message shows what was said there.
        Event::Edited => {
            let said = (message.kind == K::Room).then(|| room_message(&message.text)).flatten();
            let text = said.map_or_else(|| json!(message.text), |(_, said)| said);
            let patch = json!({ "text": text, "edited": true, "delivery": word(&message.state), "error": message.last_error });
            records.push(Record::Change(message_entry(&message.message_id), patch, EDITED));
        }
        // Or took it back: nothing of what it said stays.
        Event::Deleted => {
            let patch = json!({ "deleted": true, "delivery": word(&message.state), "error": message.last_error });
            records.push(Record::Change(message_entry(&message.message_id), patch, DELETED));
        }
        // A step of a message's delivery.
        _ => {
            let now = (message.state, message.last_error.clone());
            if was.is_some_and(|was| *was == now) {
                return records;
            }
            // The person's pick is part of the question's entry.
            let id = match (message.kind, &message.client_id) {
                (K::Choice, Some(asked)) => message_entry(asked),
                _ => message_entry(&message.message_id),
            };
            let patch = json!({ "delivery": word(&message.state), "error": message.last_error });
            records.push(Record::Update(id, patch));
        }
    }
    records
}

/// How the `client_id` of a message begins that the person sent with "continue".
pub const CONTINUES: &str = "continue:";

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "2026-12-22T00:00:00Z";

    #[test]
    fn what_is_shown_to_the_person_for_others_counts_as_said() {
        let own = |author: &str, kind: Kind, body: Value| said("bot:a", author, kind, &body);
        // The bot's own words, and not what it or others say to another bot.
        assert!(own("bot:a", Kind::Text, json!({"text": "Hi"})));
        assert!(!own("bot:a", Kind::Text, json!({"text": "Hi", "to": "b"})));
        assert!(!own("bot:b", Kind::Text, json!({"text": "Hi", "source": "dm", "delivery": "queued"})));
        // What a subagent or another bot asks the person here.
        assert!(own("task:s-1", Kind::Approval, json!({"state": "pending"})));
        assert!(own("bot:b", Kind::Choice, json!({"asker": {"id": "b"}})));
        // What came of a job that was handed over, in either form.
        assert!(own("bot:b", Kind::Text, json!({"source": "handoff", "text": "Done"})));
        assert!(own("bot:b", Kind::Text, json!({"source": "answer", "hand_off": true, "delivery": "cancelled"})));
        assert!(!own("bot:b", Kind::Text, json!({"source": "answer", "delivery": "queued"})));
        // A job's card is the daemon's, and nothing the person wrote is news to them.
        assert!(!own("task:s-1", Kind::System, json!({"type": "job"})));
        assert!(!own("user", Kind::Text, json!({"text": "Hi", "delivery": "queued"})));
    }

    fn timeline(dir: &std::path::Path) -> Timeline {
        Timeline::open(dir.join("timeline"), Arc::new(Events::new("r".into())))
    }

    fn text(author: &str, text: &str) -> NewEntry {
        NewEntry {
            id: None,
            author: author.into(),
            kind: Kind::Text,
            turn: Some("t1".into()),
            reply_to: None,
            body: json!({ "text": text }),
        }
    }

    #[test]
    fn entries_are_numbered_and_updates_are_folded_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        let timeline = timeline(tmp.path());
        let conv = "bot:ada";
        let first = timeline.append(conv, text("user", "Hi"), AT).unwrap();
        assert_eq!((first.seq, first.id.as_str()), (1, "e-1"));
        let tool = NewEntry {
            id: Some("tool-1".into()),
            kind: Kind::Tool,
            body: json!({ "name": "Bash", "status": "running" }),
            ..text("bot:ada", "")
        };
        timeline.append(conv, tool, AT).unwrap();
        let later = "2026-12-22T00:00:05Z";
        let done = json!({ "status": "done", "duration_ms": 5000 });
        timeline.update(conv, "tool-1", done.clone(), later).unwrap();
        timeline.update(conv, "nobody", json!({ "x": 1 }), later).unwrap();
        timeline.append(conv, text("bot:ada", "Done"), later).unwrap();

        let entries = timeline.entries(conv).unwrap();
        let seqs: Vec<u64> = entries.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, [1, 2, 5]);
        let body = json!({ "name": "Bash", "status": "done", "duration_ms": 5000 });
        assert_eq!(entries[1].body, body);
        assert_eq!(entries[1].updated_at.as_deref(), Some(later));
        assert_eq!(entries[0].updated_at, None);
        // A page: the newest below a seq.
        let page = timeline.list(conv, 1, Some(5)).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "tool-1");
        // As JSON, with the fields the chat reads.
        let shown = serde_json::to_value(&entries[2]).unwrap();
        let expected = json!({
            "seq": 5, "id": "e-5", "conv": conv, "at": later, "author": "bot:ada", "kind": "text",
            "turn": "t1", "reply_to": null, "body": { "text": "Done" },
        });
        assert_eq!(shown, expected);
        // Each line is an event, in order.
        let events = timeline.events().since(Some("r-0"), None, Default::default(), || {});
        let kinds: Vec<_> = events.events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["entry", "entry", "update", "update", "entry"]);
        assert_eq!(events.events[2]["body"], done);
        assert_eq!(events.events[2]["id"], "tool-1");
    }

    #[test]
    fn a_timeline_goes_on_after_a_restart_and_drops_a_torn_line() {
        let tmp = tempfile::tempdir().unwrap();
        let conv = "bot:ada";
        {
            let timeline = timeline(tmp.path());
            timeline.append(conv, text("user", "one"), AT).unwrap();
            timeline.append(conv, text("bot:ada", "two"), AT).unwrap();
        }
        let path = tmp.path().join("timeline").join("bot-ada.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"seq\":3,\"id\":\"e-3\",\"conv").unwrap();
        drop(file);
        let timeline = timeline(tmp.path());
        let third = timeline.append(conv, text("bot:ada", "three"), AT).unwrap();
        assert_eq!(third.seq, 3);
        let texts: Vec<_> = timeline.entries(conv).unwrap().into_iter().map(|e| e.body["text"].clone()).collect();
        assert_eq!(texts, [json!("one"), json!("two"), json!("three")]);
    }

    #[test]
    fn only_bots_and_rooms_are_conversations() {
        let tmp = tempfile::tempdir().unwrap();
        let timeline = timeline(tmp.path());
        for conv in ["ada", "bot:", "bot:../x", "user:ada", "bot:a/b", "room:a:b"] {
            assert!(timeline.append(conv, text("user", "x"), AT).is_err(), "{conv}");
            assert!(timeline.entries(conv).is_err(), "{conv}");
        }
        assert!(timeline.entries("room:lab").unwrap().is_empty());
        assert!(!timeline.exists("room:lab"));
    }

    #[test]
    fn seen_marks_are_kept_and_never_go_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (ada, bob) = ("bot:ada".to_owned(), "bot:bob".to_owned());
        let convs = [ada.clone(), bob.clone()];
        {
            let timeline = timeline(tmp.path());
            timeline.append(&ada, text("user", "Hi"), AT).unwrap();
            timeline.append(&ada, text("bot:ada", "Hello"), AT).unwrap();
            timeline.append(&ada, text("user", "More"), AT).unwrap();
            timeline.append(&bob, text("bot:ada", "not bob's own"), AT).unwrap();
            let (seen, last) = timeline.marks(&convs);
            assert!(seen.is_empty());
            // What the bot said, not what was said to it.
            assert_eq!((last[&ada], last[&bob]), (2, 0));
            assert_eq!(timeline.see(&ada, Some(2), AT).unwrap(), 2);
            assert_eq!(timeline.see(&ada, Some(1), AT).unwrap(), 2);
            // Never beyond its end.
            assert_eq!(timeline.see(&ada, Some(99), AT).unwrap(), 3);
            assert_eq!(timeline.see(&bob, None, AT).unwrap(), 1);
        }
        let timeline = timeline(tmp.path());
        let (seen, last) = timeline.marks(&convs);
        assert_eq!((seen[&ada], seen[&bob], last[&ada]), (3, 1, 2));
        timeline.remove(&ada).unwrap();
        let (seen, last) = timeline.marks(&convs);
        assert_eq!((seen.get(&ada), last[&ada]), (None, 0));
        assert!(timeline.entries(&ada).unwrap().is_empty());
    }

    #[test]
    fn what_is_long_is_cut() {
        assert_eq!(clip("short", 10), ("short".to_owned(), false));
        assert_eq!(clip("häää", 2), ("h…".to_owned(), true));
        let small = json!({ "command": "make" });
        assert_eq!(clip_value(&small, 100), (small.clone(), false));
        let (cut, was_cut) = clip_value(&json!({ "command": "x".repeat(100) }), 20);
        assert!(was_cut);
        assert_eq!(cut.as_str().unwrap().chars().count(), 21);
    }
    #[test]
    fn a_compacted_timeline_folds_its_updates_and_keeps_what_is_new_or_waits() {
        let tmp = tempfile::tempdir().unwrap();
        let conv = "bot:ada";
        let old = "2026-01-01T00:00:00.000Z";
        let now = crate::time::parse("2026-03-01T00:00:00.000Z").unwrap();
        let new = "2026-02-27T00:00:00.000Z";
        let policy = Policy { keep_entries: 2, keep_ms: 30 * 24 * 60 * 60 * 1000, ..Policy::default() };
        let (tool_id, approval_id, last_seq);
        {
            let timeline = timeline(tmp.path());
            for n in 0..10 {
                timeline.append(conv, text(if n % 2 == 0 { "user" } else { "bot:ada" }, &format!("old {n}")), old).unwrap();
            }
            // Something that still waits for the person, from long ago.
            let asks = NewEntry { kind: Kind::Approval, body: json!({ "tool": "Bash", "state": "pending" }), ..text("bot:ada", "") };
            approval_id = timeline.append(conv, asks, old).unwrap().id;
            // A line of the store that shows as nothing: only how far it is mirrored.
            timeline.mark(conv, 41).unwrap();
            let tool = NewEntry { kind: Kind::Tool, body: json!({ "name": "Bash", "status": "running" }), ..text("bot:ada", "") };
            tool_id = timeline.append(conv, tool, new).unwrap().id;
            timeline.update(conv, &tool_id, json!({ "status": "done", "output": "made" }), new).unwrap();
            timeline.append(conv, text("bot:ada", "new 1"), new).unwrap();
            last_seq = timeline.append(conv, text("user", "new 2"), new).unwrap().seq;
            timeline.see(conv, Some(3), new).unwrap();
            // Short as it is, it is left alone unless that is asked for.
            assert_eq!(timeline.compact(conv, now, &policy, false).unwrap(), None);
            let trimmed = timeline.compact(conv, now, &policy, true).unwrap().unwrap();
            assert_eq!((trimmed.log, trimmed.id.as_str(), trimmed.trimmed), ("timeline", conv, 10));
            assert_eq!((trimmed.lines_before, trimmed.lines_after), (16, 5));
            assert!(trimmed.bytes_after < trimmed.bytes_before);
            // Nothing to do a second time.
            assert_eq!(timeline.compact(conv, now, &policy, true).unwrap(), None);
        }
        let path = tmp.path().join("timeline/bot-ada.jsonl");
        let file = fs::read_to_string(&path).unwrap();
        let marker: Value = serde_json::from_str(file.lines().next().unwrap()).unwrap();
        assert_eq!(marker["compacted"]["trimmed_total"], 10);
        assert_eq!(marker["compacted"]["first_at"], old);
        assert_eq!(marker["compacted"]["through_seq"], 10);
        assert_eq!((marker["seq"].as_u64(), marker["src"].as_u64()), (Some(last_seq), Some(41)));
        assert!(!file.contains("\"update\"") && !file.contains("old 4"));
        // Read anew, as after a restart: what waits and what is new is there, as it was.
        let timeline = timeline(tmp.path());
        let entries = timeline.entries(conv).unwrap();
        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, [approval_id.as_str(), tool_id.as_str(), "e-15", "e-16"]);
        assert_eq!(entries[0].body["state"], "pending");
        assert_eq!((&entries[1].body["status"], &entries[1].body["output"], entries[1].updated_at.as_deref()), (&json!("done"), &json!("made"), Some(new)));
        assert_eq!(entries[1].seq, 13);
        // The numbers go on from where they were, the store is mirrored as far as before, and what was seen stays seen.
        assert_eq!(timeline.mirrored(conv), 41);
        let (seen, last) = timeline.marks(&[conv.to_owned()]);
        assert_eq!((seen[conv], last[conv]), (3, 15));
        let next = timeline.append(conv, text("bot:ada", "after"), new).unwrap();
        assert_eq!((next.seq, next.id.as_str()), (last_seq + 1, "e-17"));
        // What waits can still be decided.
        timeline.update(conv, &approval_id, json!({ "state": "allowed" }), new).unwrap();
        assert_eq!(timeline.get(conv, &approval_id).unwrap().unwrap().body["state"], "allowed");
        assert_eq!(timeline.compacted(conv)["trimmed_total"], 10);

        // What was said last is not forgotten with the entry that said it.
        let quiet = "bot:bob";
        timeline.append(quiet, text("bot:bob", "long ago"), old).unwrap();
        for n in 0..3 {
            timeline.append(quiet, text("user", &format!("mine {n}")), old).unwrap();
        }
        let none = Policy { keep_entries: 1, ..policy.clone() };
        assert_eq!(timeline.compact(quiet, now, &none, true).unwrap().unwrap().trimmed, 3);
        let again = self::timeline(tmp.path());
        assert_eq!(again.marks(&[quiet.to_owned()]).1[quiet], 1);
        assert_eq!(again.entries(quiet).unwrap().len(), 1);
    }

}
