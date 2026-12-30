//! What is on record of the channels.
//!
//! `<home>/.state/channels/<id>.json` is a connection with its links, replaced
//! whole on each change. `<id>.jsonl` beside it has a line per step of each
//! message that came in or goes out, with the whole record as it stood
//! afterwards. What is done next follows from that alone (see
//! `service::channels`). Old messages are dropped when it is opened. Tokens are
//! elsewhere (see `secrets`).
//!
//! Part of the store, whose lock guards the files.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use super::{IncomingAttachment, MessageKind, Messenger, Place};
use crate::drafts;
use crate::files::{append_line, read_lines, write_atomic};
use crate::paths::validate_bot_id;
use crate::store::{create_private_dir, new_id};
use crate::time;
use crate::timeline::Timeline;

/// Messages of bots that wait for the person, for each bot.
pub const MAX_WAITING: usize = 10;
const MAX_LINKS: usize = 100;
const MAX_ALLOWED: usize = 100;
const MAX_PER_HOUR: u32 = 1_000;
/// Finished messages kept for each connection, each way.
const KEPT: usize = 500;
/// Newer ones are kept, however many: their keys say what was sent already.
const KEPT_MS: u64 = 48 * 3_600_000;
/// How old a missed message may be, in seconds, to be answered as if it had just come.
pub const DEFAULT_CATCH_UP_S: u64 = 3_600;
const MAX_CATCH_UP_S: u64 = 30 * 86_400;

/// Who reads what is written in a channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reader {
    Bot(String),
    Room(String),
}

/// A channel, or one thread in it, and a bot or room.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// How commands and bots call it. No two links of any connection share one.
    pub name: String,
    #[serde(flatten)]
    pub place: Place,
    pub reader: Reader,
    /// The messenger's ids of who may write to the bot here. Nobody else can.
    pub allow: Vec<String>,
    /// Those of them who are the person: their word to stop stops the bot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
    /// Only messages that mention the app, and what follows in their threads.
    pub mention_only: bool,
    /// How routines of the bot ended is posted here too.
    pub notices: bool,
    /// Messages taken in an hour.
    pub per_hour: u32,
    /// The messenger's id of the last message that was handled here. After
    /// the daemon was off, what follows it is fetched (see `Adapter::backfill`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// A missed message older than so many seconds is not answered by
    /// itself: the person is told of it in a summary.
    #[serde(default = "default_catch_up_s")]
    pub catch_up_s: u64,
    /// Files that come with a message are taken in.
    #[serde(default = "yes")]
    pub allow_attachments: bool,
    pub created_at: String,
}

fn default_catch_up_s() -> u64 {
    DEFAULT_CATCH_UP_S
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub messenger: Messenger,
    pub enabled: bool,
    pub links: Vec<Link>,
    pub created_at: String,
    pub updated_at: String,
}

impl Connection {
    /// The link for a message: a thread's own before its channel's.
    pub fn link(&self, place: &Place) -> Option<&Link> {
        let exact = self.links.iter().find(|l| place.thread.is_some() && l.place == *place);
        exact.or_else(|| self.links.iter().find(|l| l.place.thread.is_none() && l.place.channel == place.channel))
    }

    fn validate(&self) -> io::Result<()> {
        name(&self.id)?;
        if self.links.len() > MAX_LINKS {
            return Err(invalid(format!("a connection has at most {MAX_LINKS} links")));
        }
        for (i, link) in self.links.iter().enumerate() {
            name(&link.name)?;
            for id in [&link.place.channel].into_iter().chain(&link.place.thread).chain(&link.allow) {
                if id.is_empty() || id.len() > 200 || !id.chars().all(|c| c.is_ascii_graphic()) {
                    return Err(invalid(format!("{id:?} is no id of a channel, thread or person")));
                }
            }
            if link.allow.is_empty() || link.allow.len() > MAX_ALLOWED {
                return Err(invalid(format!("say who may write there: 1 to {MAX_ALLOWED} ids, with --allow")));
            }
            if !(1..=MAX_PER_HOUR).contains(&link.per_hour) {
                return Err(invalid(format!("messages an hour go from 1 to {MAX_PER_HOUR}")));
            }
            if link.owners.iter().any(|owner| !link.allow.contains(owner)) {
                return Err(invalid("an owner has to be among those who may write there"));
            }
            if link.catch_up_s > MAX_CATCH_UP_S {
                return Err(invalid(format!("missed messages are caught up for at most {MAX_CATCH_UP_S} seconds (30 days)")));
            }
            if link.cursor.as_ref().is_some_and(|c| c.is_empty() || c.len() > 200 || !c.chars().all(|c| c.is_ascii_graphic())) {
                return Err(invalid("that is no place in a channel to go on from"));
            }
            if self.links[..i].iter().any(|other| other.place == link.place) {
                return Err(invalid(format!("{} is linked already; unlink it first", link.place.channel)));
            }
        }
        Ok(())
    }
}

/// A message that came in and was given to a bot or room. Its text is there, not here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    /// Also of the message in the bot's queue or the room.
    pub id: String,
    /// The messenger's.
    pub outer_id: String,
    pub link: String,
    pub reader: Reader,
    pub reply_to: Place,
    pub from: String,
    /// Its answer, or more of the room's, may still come.
    pub open: bool,
    /// The last message of the room that was sent on.
    #[serde(default)]
    pub room_seq: u64,
    pub at_ms: u64,
    /// What it was: a message, or an edit, delete or reaction to one.
    #[serde(default, skip_serializing_if = "is_message")]
    pub kind: MessageKind,
    /// The messenger's id of it in its channel, which edits and reactions name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// The files that came with it: what they are, never their bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<IncomingAttachment>,
}

fn is_message(kind: &MessageKind) -> bool {
    *kind == MessageKind::Message
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutState {
    /// For the person to accept.
    Waiting,
    Queued,
    Sending,
    Sent,
    Failed,
    /// It may have been posted; only the person can say whether to send it again.
    Unsure,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outgoing {
    pub id: String,
    /// The same thing is not sent twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub connection: String,
    pub link: String,
    pub to: Place,
    /// Whose it is; none for the person's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    pub text: String,
    /// Files that go along: the ids of their blobs (see `blobs`), never their bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// A card that goes along, for the messenger to show as it can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<Value>,
    pub state: OutState,
    /// Why the person is asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Of a long text, the pieces that were posted.
    #[serde(default)]
    pub parts_sent: usize,
    #[serde(default)]
    pub attempts: u32,
    /// The person was told that it waits for them.
    #[serde(default)]
    pub told: bool,
    /// It is in its bot's timeline, as the draft it is (see `drafts`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shown: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_ms: Option<u64>,
    pub created_at: String,
    pub updated_at: String,
}

/// What a sender asks for.
#[derive(Clone, Debug, Default)]
pub struct NewOutgoing {
    pub key: Option<String>,
    pub connection: String,
    pub link: String,
    pub to: Place,
    pub bot: Option<String>,
    pub text: String,
    /// Why the person has to accept it first; without one it goes out.
    pub reason: Option<String>,
    /// The ids of the blobs that go along.
    pub attachments: Vec<String>,
    pub card: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Line {
    at: String,
    #[serde(flatten)]
    record: Record,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Record {
    Received(Received),
    Outgoing(Outgoing),
}

pub struct Channels {
    dir: PathBuf,
    connections: BTreeMap<String, Connection>,
    /// By connection, oldest first.
    received: BTreeMap<String, Vec<Received>>,
    /// By id, so oldest first.
    outgoing: BTreeMap<String, Outgoing>,
    /// Where what waits for the person shows as a draft.
    timeline: Option<Arc<Timeline>>,
}

impl Channels {
    pub fn open(dir: PathBuf, now: u64, timeline: Option<Arc<Timeline>>) -> io::Result<Self> {
        create_private_dir(&dir)?;
        let mut channels = Self { dir, connections: BTreeMap::new(), received: BTreeMap::new(), outgoing: BTreeMap::new(), timeline };
        for entry in fs::read_dir(&channels.dir)? {
            let path = entry?.path();
            let id = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_suffix(".json"));
            let Some(id) = id.filter(|id| name(id).is_ok()) else { continue };
            // A broken one receives and sends nothing. The others go on.
            match fs::read(&path).and_then(|text| Ok(serde_json::from_slice::<Connection>(&text)?)) {
                Ok(connection) if connection.id == id => drop(channels.connections.insert(id.to_owned(), connection)),
                Ok(_) => eprintln!("nightherd-botd: {} is for another connection", path.display()),
                Err(e) => eprintln!("nightherd-botd: cannot read {}: {e}", path.display()),
            }
        }
        for id in channels.connections.keys().cloned().collect::<Vec<_>>() {
            let mut lines = 0;
            read_lines(&channels.log(&id), |line| {
                let line: Line = serde_json::from_slice(line)?;
                channels.apply(&id, line.record);
                lines += 1;
                Ok(())
            })?;
            channels.compact(&id, lines, now)?;
        }
        let cut: Vec<_> = channels.outgoing.values().filter(|o| o.state == OutState::Sending).map(|o| o.id.clone()).collect();
        for id in cut {
            channels.change(&id, now, |out| {
                out.state = OutState::Unsure;
                out.error = Some("the daemon ended while it was being sent".into());
            })?;
        }
        Ok(channels)
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn log(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    fn apply(&mut self, connection: &str, record: Record) {
        match record {
            Record::Outgoing(out) => drop(self.outgoing.insert(out.id.clone(), out)),
            Record::Received(new) => {
                let received = self.received.entry(connection.to_owned()).or_default();
                match received.iter_mut().rfind(|known| known.id == new.id) {
                    Some(known) => *known = new,
                    None => received.push(new),
                }
            }
        }
    }

    fn append(&mut self, connection: &str, record: Record, now: u64) -> io::Result<()> {
        let line = Line { at: time::rfc3339(now), record };
        append_line(&self.log(connection), &serde_json::to_vec(&line)?)?;
        self.apply(connection, line.record);
        Ok(())
    }

    /// Drops old messages, and writes the log anew once most of it is history nobody can see.
    fn compact(&mut self, id: &str, lines: usize, now: u64) -> io::Result<()> {
        if let Some(received) = self.received.get_mut(id) {
            let mut old = received.iter().filter(|r| !r.open).count().saturating_sub(KEPT);
            received.retain(|r| {
                let drop = !r.open && old > 0 && now.saturating_sub(r.at_ms) > KEPT_MS;
                old -= usize::from(drop);
                !drop
            });
        }
        let over = |o: &&Outgoing| o.connection == id && matches!(o.state, OutState::Sent | OutState::Rejected);
        let old = self.outgoing.values().filter(over).count().saturating_sub(KEPT);
        let old: Vec<_> = self.outgoing.values().filter(over).take(old).filter(|o| time::parse(&o.created_at).is_none_or(|at| now.saturating_sub(at) > KEPT_MS)).map(|o| o.id.clone()).collect();
        for id in old {
            self.outgoing.remove(&id);
        }
        let received = self.received.get(id).into_iter().flatten().cloned().map(Record::Received);
        let records: Vec<_> = received.chain(self.outgoing.values().filter(|o| o.connection == id).cloned().map(Record::Outgoing)).collect();
        if lines <= records.len() * 4 + 100 {
            return Ok(());
        }
        let mut text = Vec::new();
        for record in records {
            serde_json::to_writer(&mut text, &Line { at: time::rfc3339(now), record })?;
            text.push(b'\n');
        }
        write_atomic(&self.log(id), &text)
    }

    // Connections

    pub fn connections(&self) -> impl Iterator<Item = &Connection> {
        self.connections.values()
    }

    pub fn connection(&self, id: &str) -> io::Result<&Connection> {
        self.connections.get(id).ok_or_else(|| missing("connection", id))
    }

    /// Makes or replaces one. On an error nothing changed.
    pub fn save(&mut self, mut connection: Connection, now: u64) -> io::Result<Connection> {
        connection.validate()?;
        let others = self.connections.values().filter(|c| c.id != connection.id).flat_map(|c| &c.links);
        let names: Vec<_> = others.chain(&connection.links).map(|l| &l.name).collect();
        for (i, name) in names.iter().enumerate() {
            if names[..i].contains(name) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("there is a link {name:?} already; choose another name with --as")));
            }
        }
        connection.updated_at = time::rfc3339(now);
        write_atomic(&self.file(&connection.id), format!("{:#}\n", serde_json::to_value(&connection)?).as_bytes())?;
        self.connections.insert(connection.id.clone(), connection.clone());
        Ok(connection)
    }

    pub fn delete(&mut self, id: &str) -> io::Result<()> {
        self.connection(id)?;
        // The definition first: without it the log is nothing's.
        fs::remove_file(self.file(id))?;
        self.connections.remove(id);
        self.received.remove(id);
        self.outgoing.retain(|_, o| o.connection != id);
        match fs::remove_file(self.log(id)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Every link with its connection.
    pub fn links(&self) -> impl Iterator<Item = (&Connection, &Link)> {
        self.connections.values().flat_map(|c| c.links.iter().map(move |l| (c, l)))
    }

    pub fn named(&self, name: &str) -> io::Result<(&Connection, &Link)> {
        self.links().find(|(_, l)| l.name == name).ok_or_else(|| missing("link", name))
    }

    pub fn unlink(&mut self, name: &str, now: u64) -> io::Result<Link> {
        let (connection, link) = self.named(name)?;
        let (mut connection, link) = (connection.clone(), link.clone());
        connection.links.retain(|l| l.name != name);
        self.save(connection, now)?;
        for received in self.received.values().flatten().filter(|r| r.open && r.link == name).cloned().collect::<Vec<_>>() {
            self.close(&received.id, now)?;
        }
        let waits = |o: &&Outgoing| o.link == name && !matches!(o.state, OutState::Sending | OutState::Sent | OutState::Rejected);
        for id in self.outgoing.values().filter(waits).map(|o| o.id.clone()).collect::<Vec<_>>() {
            self.change(&id, now, |out| {
                out.error = Some(unlinked(out.state == OutState::Unsure || out.parts_sent > 0));
                out.state = OutState::Rejected;
            })?;
        }
        Ok(link)
    }

    /// Changes one link and nothing else of its connection. On an error nothing changed.
    pub fn change_link(&mut self, name: &str, now: u64, change: impl FnOnce(&mut Link)) -> io::Result<Link> {
        let mut connection = self.named(name)?.0.clone();
        let link = connection.links.iter_mut().find(|l| l.name == name).ok_or_else(|| missing("link", name))?;
        change(link);
        let link = link.clone();
        self.save(connection, now)?;
        Ok(link)
    }

    /// Remembers how far a link was read. It only goes forward: a message
    /// that comes again does not make the next catch-up begin earlier.
    /// `None` forgets it.
    pub fn set_cursor(&mut self, name: &str, cursor: Option<&str>, now: u64) -> io::Result<Link> {
        let link = self.named(name)?.1;
        let same = link.cursor.as_deref() == cursor;
        let back = matches!((link.cursor.as_deref(), cursor), (Some(known), Some(new)) if !after(new, known));
        if same || back {
            return Ok(link.clone());
        }
        self.change_link(name, now, |link| link.cursor = cursor.map(str::to_owned))
    }

    /// Who of those that may write there is the person. Not for a room.
    pub fn set_owners(&mut self, name: &str, owners: Vec<String>, now: u64) -> io::Result<Link> {
        if !owners.is_empty() && matches!(self.named(name)?.1.reader, Reader::Room(_)) {
            return Err(invalid("a room has no owner in a channel"));
        }
        self.change_link(name, now, |link| link.owners = owners)
    }

    pub fn set_catch_up(&mut self, name: &str, catch_up_s: u64, now: u64) -> io::Result<Link> {
        self.change_link(name, now, |link| link.catch_up_s = catch_up_s)
    }

    pub fn set_allow_attachments(&mut self, name: &str, allow: bool, now: u64) -> io::Result<Link> {
        self.change_link(name, now, |link| link.allow_attachments = allow)
    }

    /// A bot or room is gone, and a new one of that name is another.
    pub fn forget(&mut self, reader: &Reader, now: u64) -> io::Result<()> {
        let names: Vec<_> = self.links().filter(|(_, l)| l.reader == *reader).map(|(_, l)| l.name.clone()).collect();
        names.iter().try_for_each(|name| self.unlink(name, now).map(drop))
    }

    // Messages

    /// Of one connection, oldest first.
    pub fn received(&self, connection: &str) -> &[Received] {
        self.received.get(connection).map_or(&[], Vec::as_slice)
    }

    /// Each with its connection.
    pub fn open_ones(&self) -> Vec<(String, Received)> {
        let all = self.received.iter().flat_map(|(id, received)| received.iter().map(move |r| (id, r)));
        all.filter(|(_, r)| r.open).map(|(id, r)| (id.clone(), r.clone())).collect()
    }

    pub fn save_received(&mut self, connection: &str, received: Received, now: u64) -> io::Result<()> {
        self.append(connection, Record::Received(received), now)
    }

    /// The message of a connection that the messenger calls `external_id` in
    /// `channel`: what an edit, a delete or a reaction is about.
    pub fn by_external_id(&self, connection: &str, channel: &str, external_id: &str) -> Option<&Received> {
        let is = |r: &&Received| r.kind == MessageKind::Message && r.reply_to.channel == channel && r.external_id.as_deref() == Some(external_id);
        self.received(connection).iter().rfind(is)
    }

    /// Nothing more is expected for it.
    pub fn close(&mut self, id: &str, now: u64) -> io::Result<()> {
        let known = self.open_ones().into_iter().find(|(_, r)| r.id == id);
        let Some((connection, received)) = known else { return Ok(()) };
        self.save_received(&connection, Received { open: false, ..received }, now)
    }

    pub fn outgoing(&self) -> impl DoubleEndedIterator<Item = &Outgoing> {
        self.outgoing.values()
    }

    pub fn out(&self, id: &str) -> io::Result<&Outgoing> {
        self.outgoing.get(id).ok_or_else(|| missing("message", id))
    }

    /// Records a message, or returns the one with the same key, with `true`.
    pub fn send(&mut self, new: NewOutgoing, now: u64) -> io::Result<(Outgoing, bool)> {
        if let Some(known) = self.outgoing.values().rfind(|o| new.key.is_some() && o.key == new.key) {
            return Ok((known.clone(), true));
        }
        let waiting = self.outgoing.values().filter(|o| o.state == OutState::Waiting && o.bot.is_some() && o.bot == new.bot).count();
        if new.reason.is_some() && waiting >= MAX_WAITING {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("{waiting} messages already wait for the person")));
        }
        let mut out = Outgoing {
            id: new_id('x', now),
            key: new.key,
            connection: new.connection,
            link: new.link,
            to: new.to,
            bot: new.bot,
            text: new.text,
            attachments: new.attachments,
            card: new.card,
            state: if new.reason.is_some() { OutState::Waiting } else { OutState::Queued },
            reason: new.reason,
            error: None,
            parts_sent: 0,
            attempts: 0,
            told: false,
            shown: false,
            next_attempt_ms: None,
            created_at: time::rfc3339(now),
            updated_at: time::rfc3339(now),
        };
        self.show(None, &mut out);
        self.append(&out.connection.clone(), Record::Outgoing(out.clone()), now)?;
        Ok((out, false))
    }

    pub fn change(&mut self, id: &str, now: u64, change: impl FnOnce(&mut Outgoing)) -> io::Result<Outgoing> {
        let before = self.out(id)?.clone();
        let mut out = before.clone();
        change(&mut out);
        out.updated_at = time::rfc3339(now);
        self.show(Some(&before), &mut out);
        self.append(&out.connection.clone(), Record::Outgoing(out.clone()), now)?;
        Ok(out)
    }

    /// A bot's message that waits for the person is a draft in that bot's
    /// chat, from the moment it waits, and stays one whatever becomes of it.
    /// What goes out by itself never shows there.
    fn show(&self, before: Option<&Outgoing>, out: &mut Outgoing) {
        let Some(timeline) = self.timeline.as_ref().filter(|_| out.bot.is_some()) else { return };
        let draft = drafts::of_outgoing(out);
        if out.shown {
            let before = before.map(drafts::of_outgoing);
            drafts::show(timeline, before.as_ref(), &draft, &out.updated_at);
        } else if draft.state.waits() {
            drafts::show(timeline, None, &draft, &out.updated_at);
            out.shown = true;
        }
    }
}

/// Why something does not go out any more. `posted`: it, or a part of it, may have been, all the same.
pub fn unlinked(posted: bool) -> String {
    format!("the link was removed{}", if posted { "; it may have been posted before" } else { "" })
}

/// Whether a place in a channel comes after another. Ids that count up
/// (Slack's `1700000000.000100`, Telegram's numbers) are compared as numbers;
/// anything else is taken as newer.
pub fn after(new: &str, known: &str) -> bool {
    let parts = |id: &str| {
        let (whole, part) = id.split_once('.').unwrap_or((id, ""));
        let digits = part.chars().all(|c| c.is_ascii_digit());
        whole.parse::<u64>().ok().filter(|_| digits).map(|whole| (whole, format!("{part:0<12}")))
    };
    match (parts(new), parts(known)) {
        (Some(new), Some(known)) => new > known,
        _ => new != known,
    }
}

fn name(text: &str) -> io::Result<()> {
    validate_bot_id(text).map_err(|_| invalid(format!("invalid name {text:?}: use 1-64 letters, digits, '-' or '_'")))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn missing(what: &str, id: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no {what} {id:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> Link {
        Link {
            name: "eng".into(),
            place: Place { channel: "C1".into(), thread: None },
            reader: Reader::Bot("ada".into()),
            allow: vec!["U1".into(), "U2".into()],
            owners: Vec::new(),
            mention_only: false,
            notices: false,
            per_hour: 60,
            cursor: None,
            catch_up_s: DEFAULT_CATCH_UP_S,
            allow_attachments: true,
            created_at: time::rfc3339(1),
        }
    }

    fn open(dir: &std::path::Path) -> Channels {
        Channels::open(dir.to_owned(), 1_000, None).unwrap()
    }

    fn connected(dir: &std::path::Path) -> Channels {
        let mut channels = open(dir);
        let at = time::rfc3339(1);
        let new = Connection { id: "work".into(), messenger: Messenger::Telegram, enabled: true, links: vec![link()], created_at: at, updated_at: String::new() };
        channels.save(new, 1_000).unwrap();
        channels
    }

    #[test]
    fn a_link_from_before_reads_with_the_new_settings_at_their_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let old = serde_json::json!({
            "id": "work", "messenger": "slack", "enabled": true, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "links": [{"name": "eng", "channel": "C1", "reader": {"bot": "ada"}, "allow": ["U1"], "mention_only": true, "notices": false,
                "per_hour": 60, "created_at": "2026-01-01T00:00:00Z"}],
        });
        fs::write(tmp.path().join("work.json"), old.to_string()).unwrap();
        let old_line = r#"{"at":"2026-01-01T00:00:00Z","received":{"id":"m1","outer_id":"C1:1.0","link":"eng","reader":{"bot":"ada"},"reply_to":{"channel":"C1","thread":"1.0"},"from":"U1","open":true,"at_ms":900}}"#;
        fs::write(tmp.path().join("work.jsonl"), format!("{old_line}\n")).unwrap();
        let channels = open(tmp.path());
        let link = channels.named("eng").unwrap().1;
        assert_eq!((&link.cursor, link.catch_up_s, link.allow_attachments, link.owners.len()), (&None, 3_600, true, 0));
        let received = &channels.received("work")[0];
        assert_eq!((received.kind, &received.external_id, received.attachments.len()), (MessageKind::Message, &None, 0));
        // And is written without what it does not have.
        let written = serde_json::to_value(link).unwrap();
        assert!(written.get("cursor").is_none() && written["catch_up_s"] == 3_600 && written["allow_attachments"] == true, "{written}");
    }

    #[test]
    fn a_links_cursor_owners_and_switches_change_and_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let mut channels = connected(tmp.path());
        assert_eq!(channels.set_cursor("eng", Some("1700000000.000200"), 2_000).unwrap().cursor.as_deref(), Some("1700000000.000200"));
        // Only forward.
        for (given, stands) in [("1700000000.000100", "1700000000.000200"), ("1699999999.999999", "1700000000.000200"), ("1700000000.000201", "1700000000.000201"), ("1700000001", "1700000001")] {
            assert_eq!(channels.set_cursor("eng", Some(given), 2_000).unwrap().cursor.as_deref(), Some(stands), "{given}");
        }
        assert_eq!(channels.set_cursor("eng", Some("9"), 2_000).unwrap().cursor.as_deref(), Some("1700000001"));
        assert!(channels.set_cursor("eng", Some("not a place"), 2_000).is_err());
        assert!(channels.set_cursor("none", Some("1"), 2_000).is_err());

        assert_eq!(channels.set_owners("eng", vec!["U2".into()], 2_000).unwrap().owners, ["U2"]);
        // Somebody who may not write there is no owner, and nothing changed.
        assert!(channels.set_owners("eng", vec!["U9".into()], 2_000).is_err());
        assert_eq!(channels.set_catch_up("eng", 120, 2_000).unwrap().catch_up_s, 120);
        assert!(channels.set_catch_up("eng", MAX_CATCH_UP_S + 1, 2_000).is_err());
        assert!(!channels.set_allow_attachments("eng", false, 2_000).unwrap().allow_attachments);

        let again = open(tmp.path());
        let link = again.named("eng").unwrap().1;
        assert_eq!((link.cursor.as_deref(), &link.owners[..], link.catch_up_s, link.allow_attachments), (Some("1700000001"), &["U2".to_owned()][..], 120, false));
        let mut again = again;
        assert_eq!(again.set_cursor("eng", None, 3_000).unwrap().cursor, None);
    }

    #[test]
    fn a_room_has_no_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let mut channels = connected(tmp.path());
        channels.change_link("eng", 2_000, |link| link.reader = Reader::Room("team".into())).unwrap();
        assert!(channels.set_owners("eng", vec!["U1".into()], 2_000).is_err());
        assert!(channels.set_owners("eng", Vec::new(), 2_000).is_ok());
    }

    #[test]
    fn what_a_message_was_is_on_record_and_found_by_the_messengers_id() {
        let tmp = tempfile::tempdir().unwrap();
        let mut channels = connected(tmp.path());
        let file = IncomingAttachment { id: "F1".into(), name: "a.pdf".into(), mime_type: Some("application/pdf".into()), size_bytes: Some(7), url: "F1".into() };
        let received = Received {
            id: "m1".into(),
            outer_id: "C1:41".into(),
            link: "eng".into(),
            reader: Reader::Bot("ada".into()),
            reply_to: Place { channel: "C1".into(), thread: None },
            from: "U1".into(),
            open: true,
            room_seq: 0,
            at_ms: 1_000,
            kind: MessageKind::Message,
            external_id: Some("41".into()),
            attachments: vec![file.clone()],
        };
        channels.save_received("work", received.clone(), 1_000).unwrap();
        let edit = Received { id: "m2".into(), outer_id: "C1:41:edit".into(), kind: MessageKind::Edit, attachments: Vec::new(), open: false, ..received.clone() };
        channels.save_received("work", edit, 1_100).unwrap();
        let again = open(tmp.path());
        assert_eq!(again.received("work").len(), 2);
        // The message itself, not the edit that has its id too.
        let found = again.by_external_id("work", "C1", "41").unwrap();
        assert_eq!((&found.id[..], &found.attachments), ("m1", &vec![file]));
        assert_eq!(again.received("work")[1].kind, MessageKind::Edit);
        assert!(again.by_external_id("work", "C2", "41").is_none() && again.by_external_id("work", "C1", "42").is_none());
        let log = fs::read_to_string(tmp.path().join("work.jsonl")).unwrap();
        assert!(log.contains(r#""kind":"edit""#) && log.contains(r#""external_id":"41""#) && log.contains(r#""name":"a.pdf""#), "{log}");
    }
}
