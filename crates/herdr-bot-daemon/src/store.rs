//! The durable message store: one append-only JSONL log per bot in
//! `<home>/.state/messages/<id>.jsonl`.
//!
//! A log is both the transcript and the queue: every line is one event with the
//! message as it stood afterwards, and the queue is what replaying the lines
//! gives. A change therefore lands in history and queue together or not at all.
//! Each append is synced before it is acknowledged. A line cut short by a crash
//! was never acknowledged and is dropped on open.
//!
//! Rooms live beside the logs in `<home>/.state/rooms` (see `rooms`), changes to
//! bots' memory and skills in `<home>/.state/changes` (see `changes`), subagents
//! in `<home>/.state/tasks` (see `tasks`), routines in `<home>/.state/routines`
//! (see `routines`).
//!
//! A log that grew long loses its oldest lines (see `compact`): its first
//! line is then a marker with what replaying them gave, so that the lines
//! after it mean what they meant before.
//!
//! One process owns the store at a time (`.state/lock`).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;
use std::sync::Arc;

use crate::blobs::{Attachment, Blobs, MAX_ATTACHMENTS};
use crate::changes::Changes;
use crate::compact::{self, MAX_CARRIED_KEYS, Policy, Trimmed};
use crate::channels::store::{Channels, Reader};
use crate::drafts::Drafts;
use crate::files::{FileLock, append_line, read_lines, write_atomic};
use crate::paths::{BotHome, validate_bot_id};
use crate::mentions::USER;
use crate::registry;
use crate::replies::MAX_REPLY_BYTES;
use crate::tasks::Tasks;
use crate::rooms::{Rooms, delivery_prefix};
use crate::routines::{Routines, says_nothing};
use crate::events::Events;
use crate::time;
use crate::timeline::{Shows, Timeline, Was, bot_conv, room_conv};
use crate::work::WorkTree;

/// `hc send` takes the text as one argument, and Windows caps a command line at 32,767 characters.
pub const MAX_TEXT_BYTES: usize = 24_000;
/// A session without a terminal takes a message over a pipe. More than this belongs in a file.
pub const MAX_SESSION_TEXT_BYTES: usize = 256 * 1024;
/// How much of what was said before a new session is told.
const RECENT_ENTRIES: usize = 400;
const RECENT_SAID: usize = 20;
const RECENT_BYTES: usize = 16_000;
const RECENT_EACH_CHARS: usize = 2_000;
/// Why a message is given up that was on its way when the daemon stopped.
pub const UNCERTAIN: &str = "the daemon stopped while the bot's program was taking this message, so nobody knows whether it arrived. \
                             Look at what the bot did, and send it again if it did not";
/// Why a message is cancelled that the person deleted before it was read.
pub const DELETED: &str = "you deleted it before it was read";
const PREVIEW_CHARS: usize = 160;
const MAX_KEY_BYTES: usize = 128;
/// A room delivery's key holds a room id, a message id and a bot id.
const MAX_ROOM_KEY_BYTES: usize = 320;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Delivering,
    Delivered,
    Failed,
    /// Taken back before it was typed.
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// From the person.
    Message,
    /// From another bot.
    Dm,
    /// From another bot, which gets the answer back (see `service::assistant`).
    Question,
    /// What came of such a question; `from` is the bot that was asked.
    Answer,
    /// From a room, with its context (see `rooms`).
    Room,
    /// The end of a subagent, with its report; `from` is its id (see `tasks`).
    Task,
    /// A routine is due; `from` is its id (see `routines`).
    Routine,
    /// From outside, through a messenger; `from` is the sender there (see `channels`).
    Channel,
    /// Asks the bot what is worth remembering (see `service::knowledge`).
    Reflection,
    /// What the bot answered in its terminal (see `replies`).
    Reply,
    /// A question to the person with answers to pick from, and what they
    /// picked (see `service::choices`).
    Choice,
    /// What the daemon tells the person in the bot's chat. The bot never reads it.
    Notice,
    /// What the tools returned that the bot called from blocks in its answer
    /// (see `harness::terminal::blocks`).
    Tool,
}

/// What a history line records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Queued,
    /// The bot had no terminal, so one was started for this message.
    TerminalStarted,
    Delivering,
    Delivered,
    /// Nothing was typed: the bot stopped being ready. Not counted as an attempt.
    Deferred,
    /// An attempt failed; another follows after a backoff.
    Retrying,
    Failed,
    Cancelled,
    /// Taken back while it was being typed: not queued again if that fails.
    Revoked,
    /// Found half-delivered after a restart and queued again.
    Recovered,
    /// Found half-delivered to a session without a terminal after a restart. It
    /// may have arrived, so it is given up instead of sent twice.
    Uncertain,
    /// This bot wrote to `message.bot`.
    Sent,
    /// This bot ended a turn with these words, for the person, or asks them something.
    Replied,
    /// The person changed what they wrote: the line has the new text.
    Edited,
    /// The person took back what they wrote: nothing of what it said is kept.
    Deleted,
}

/// Answers to pick from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub options: Vec<Offer>,
    /// More than one may be picked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub several: bool,
    /// Only with an answer: what was asked.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub question: String,
    /// Only with an answer: which of the options, from 0. None, if the person passed the question over.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picked: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub label: String,
    /// What it comes down to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The recipient.
    pub bot: String,
    pub kind: Kind,
    /// `user`, or the sending bot's id.
    pub from: String,
    /// Left out of history lines after the first one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Left out the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<Choice>,
    /// Files that came with it (see `blobs`). Left out the same way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    pub state: State,
    pub attempts: u32,
    /// Terminals started for this message.
    #[serde(default)]
    pub launches: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// What led to it, if another bot wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trail: Option<Trail>,
    /// The conversation in which the work it belongs to began, for a request
    /// between bots and for a result (see `work::Origin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_conv: Option<String>,
    /// The piece of work that all of that was started from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_tree: Option<String>,
    /// The subagent that asks, for a question that it puts to the person in
    /// its bot's chat. The answer goes to it, not to the bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// A question that hands the whole job over (`hand_off`): what comes of
    /// it is told in the conversation the work began in, not to the bot
    /// that handed it over. On an answer: it is such a result, on record in
    /// the log of the bot that handed the job over and never given to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hand_off: bool,
    /// For a question to the person that a bot asks while it works for
    /// another one: the conversation the work began in, where the person
    /// sees it too. The answer goes to the bot that asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relayed_to: Option<String>,
    /// For an answer: the room whose message began the turn. What was said
    /// is in the room, or the bot had nothing to add there, so the bot's own
    /// chat does not show it once more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    /// The terminal of the last attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// The last attempt went to a session without a terminal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session: bool,
    /// Why it is cancelled instead of being queued again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<String>,
    /// An answer that the bot did not hand in: the daemon took it from the
    /// screen of its terminal when its turn ended without one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub screen: bool,
    /// The person changed its text after they sent it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edited: bool,
    /// The person deleted it: it has no text and no files any more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl Message {
    /// Queued, and not tried yet.
    fn new(message_id: String, kind: Kind, from: String, bot: String, text: String, now: u64) -> Self {
        let at = time::rfc3339(now);
        Self {
            message_id,
            client_id: None,
            bot,
            kind,
            from,
            text,
            choice: None,
            attachments: Vec::new(),
            state: State::Queued,
            attempts: 0,
            launches: 0,
            next_attempt_ms: None,
            last_error: None,
            trail: None,
            origin_conv: None,
            work_tree: None,
            task: None,
            hand_off: false,
            relayed_to: None,
            room: None,
            terminal: None,
            session: false,
            revoked: None,
            screen: false,
            edited: false,
            deleted: false,
            created_at: at.clone(),
            updated_at: at,
        }
    }
}

/// What led to something a bot does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trail {
    /// So many questions and jobs in a row, without a word from anybody else.
    pub chain: u32,
    /// Somebody outside may have begun it (see `channels`).
    #[serde(default)]
    pub outside: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Rises by one per line of this bot's log.
    pub seq: u64,
    pub at: String,
    pub event: Event,
    pub message: Message,
}

/// The first line of a log whose oldest lines went (see `compact`).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Marker {
    /// The `seq` of the last line that went: the next line goes on from it.
    seq: u64,
    at: String,
    compacted: Carried,
}

/// What replaying the lines that went gave, as far as the lines after them
/// need it, and what is still known of the messages that went with them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Carried {
    /// How many lines and messages went, over all compactions.
    #[serde(default)]
    lines: u64,
    #[serde(default)]
    messages: u64,
    /// From when to when they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    through_at: Option<String>,
    /// [`Turns`] as it stood.
    #[serde(default)]
    delivered: u32,
    #[serde(default)]
    replied: u32,
    #[serde(default)]
    reflecting: bool,
    #[serde(default)]
    turn_over: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<SaidLine>,
    /// Ids of what this bot wrote to others, as far as those messages are still kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<String>,
    /// Ids of what this bot answered: the newest [`MAX_CARRIED_KEYS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replies: Vec<String>,
    /// Questions of this bot whose answers it was given, as far as the questions are still kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    told: Vec<String>,
    /// The messages that went, without their words: the newest [`MAX_CARRIED_KEYS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    keys: Vec<Gone>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SaidLine {
    from: String,
    kind: Kind,
    text: String,
    #[serde(default)]
    failed: bool,
    at: String,
}

/// A message whose lines went with a compaction: enough of it to know one
/// that is sent again under the same id or key for a repeat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Gone {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    kind: Kind,
    from: String,
    state: State,
    at: String,
}

impl Gone {
    /// The message as far as it is still known: without its words.
    fn message(&self, bot: &str) -> Message {
        Message {
            client_id: self.client_id.clone(),
            state: self.state,
            created_at: self.at.clone(),
            updated_at: self.at.clone(),
            ..Message::new(self.id.clone(), self.kind, self.from.clone(), bot.to_owned(), String::new(), 0)
        }
    }
}

/// One line of a log.
enum LogLine {
    Entry(Box<HistoryEntry>),
    Marker(Box<Marker>),
}

fn log_line(raw: &[u8]) -> serde_json::Result<LogLine> {
    match serde_json::from_slice::<HistoryEntry>(raw) {
        Ok(entry) => Ok(LogLine::Entry(Box::new(entry))),
        // What is neither is refused as a line of the log.
        Err(e) => serde_json::from_slice::<Marker>(raw).map(|marker| LogLine::Marker(Box::new(marker))).map_err(|_| e),
    }
}

/// What a line of a log is about, for telling which lines belong together:
/// the message (`m`), what the bot sent (`s`) or what it answered (`r`). An
/// answer that names the message it answers is about that one too, and the
/// person's pick is about the question it answers.
fn line_keys(entry: &HistoryEntry) -> Vec<(char, String)> {
    let message = &entry.message;
    let named = message.client_id.as_deref();
    match entry.event {
        Event::Sent => vec![('s', message.message_id.clone())],
        Event::Replied => {
            let answered = named.and_then(|key| key.split_once(':')).map(|(_, id)| id).filter(|id| !id.is_empty());
            [('r', message.message_id.clone())].into_iter().chain(answered.map(|id| ('m', id.to_owned()))).collect()
        }
        _ => {
            let asked = named.filter(|_| message.kind == Kind::Choice);
            [('m', message.message_id.clone())].into_iter().chain(asked.map(|id| ('r', id.to_owned()))).collect()
        }
    }
}

#[derive(Clone, Debug)]
pub struct NewMessage {
    pub bot: String,
    pub kind: Kind,
    pub from: String,
    pub text: String,
    /// The caller's own id for the message; made up when missing.
    pub message_id: Option<String>,
    /// The caller's idempotency key, unique per recipient and sender.
    pub client_id: Option<String>,
    /// For what another bot wrote.
    pub trail: Option<Trail>,
    /// Where the work it belongs to began, for a request between bots and a result.
    pub origin: Option<crate::work::Origin>,
    /// See [`Message::hand_off`].
    pub hand_off: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub queued: usize,
    pub delivering: usize,
    pub delivered: usize,
    pub failed: usize,
    pub cancelled: usize,
}

/// The last thing said between a bot and somebody, for lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Said {
    pub from: String,
    pub kind: Kind,
    /// Its start, on one line.
    pub text: String,
    /// A turn that ended in an error.
    pub failed: bool,
    pub at: String,
}

#[derive(Default)]
struct Log {
    next_seq: u64,
    /// Messages to this bot, oldest first.
    messages: Vec<Message>,
    /// Ids of what this bot wrote to others.
    sent: HashSet<String>,
    /// Questions of this bot whose answers are in its queue, or were.
    told: HashSet<String>,
    /// Ids of what this bot answered.
    replies: HashSet<String>,
    /// Questions to the person that wait for an answer, oldest first, and
    /// whether the person was told of each. That is not on record: after a
    /// restart they are told once more.
    open: Vec<(Message, bool)>,
    turns: Turns,
    /// The delivered message whose turn is under way, if its answer matters.
    asked: Option<String>,
    /// What the harness said began the present turn. Not on record: without it
    /// an answer is only taken for the one to `asked`.
    turn: Option<Turn>,
    /// Something is typed in since that turn began. Its answer may still be on
    /// the way, but the next prompt begins another turn.
    turn_over: bool,
    /// That turn is the first since something was typed in, and the harness
    /// did not name it. So it may be that.
    unnamed: bool,
    answers: HashMap<String, Answer>,
    last: Option<Said>,
    /// Messages whose lines went with a compaction, oldest first.
    gone: Vec<Gone>,
    /// What the log's marker says of the part that went, if it was compacted.
    carried: Option<Carried>,
}

/// What began a turn, by the mark in what was typed (see [`mark`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Turn {
    /// The message; none when it was something else, such as the person typing.
    pub message_id: Option<String>,
    /// Something else was typed in since.
    pub mixed: bool,
}

impl Turn {
    /// How an answer's record names it.
    fn key(&self) -> String {
        let how = if self.mixed { "follows" } else { "answers" };
        format!("{how}:{}", self.message_id.as_deref().unwrap_or_default())
    }
}

/// What a bot answered.
#[derive(Clone, Debug, Default)]
pub struct NewReply {
    pub id: Option<String>,
    pub text: String,
    /// Its turn ended in an error, and the text says which.
    pub failed: bool,
    /// What the harness says began the turn, if it says so with the answer.
    pub turn: Option<Turn>,
    /// A routine's session of its own found it out: no turn in the bot's terminal ended with it.
    pub by_routine: bool,
    /// Taken from the screen of the bot's terminal, not handed in by the bot.
    pub screen: bool,
    /// How it shows in the bot's timeline.
    pub shows: Shows,
    /// How it got here, for the timeline: `hook`, `reply` or `session`.
    pub via: Option<&'static str>,
    /// The room whose message began its turn (see [`Message::room`]).
    pub room: Option<String>,
}

/// How the turn that a message started ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    /// The harness said that this message began the turn, and nothing was typed since.
    pub sure: bool,
    /// It ended in an error, and the text says which.
    pub failed: bool,
    /// Taken from the screen of the bot's terminal. It may hold anything that
    /// was shown there, so it goes to nobody but the person by itself.
    pub screen: bool,
}

/// Turns since the bot was last asked to reflect. A harness that reports its
/// answers also tells of turns started in the terminal; for others, each
/// delivered message is one.
#[derive(Default)]
struct Turns {
    delivered: u32,
    replied: u32,
    /// The next answer is the one to the question itself.
    reflecting: bool,
}

impl Turns {
    fn count(&mut self, event: Event, kind: Kind) {
        match (event, kind) {
            (Event::Queued, Kind::Reflection) => *self = Self::default(),
            (Event::Delivered, Kind::Reflection) => {
                *self = Self { reflecting: true, ..Self::default() };
            }
            (Event::Delivered, _) => self.delivered += 1,
            (Event::Replied, Kind::Routine | Kind::Choice | Kind::Notice) => {}
            (Event::Replied, _) if self.reflecting => self.reflecting = false,
            (Event::Replied, _) => self.replied += 1,
            _ => {}
        }
    }
}

pub struct Store {
    home: BotHome,
    logs: BTreeMap<String, Log>,
    pub rooms: Rooms,
    pub changes: Changes,
    pub tasks: Tasks,
    pub routines: Routines,
    pub channels: Channels,
    /// What bots prepared for the person to send (see `drafts`).
    pub drafts: Drafts,
    pub work: WorkTree,
    /// What the chats show (see `timeline`). Every line of a log is mirrored there.
    pub timeline: Arc<Timeline>,
    _lock: FileLock,
}

impl Store {
    /// `None` while another process owns the store. Finishes what a crash
    /// interrupted: half-done deletions, and deliveries whose outcome nobody
    /// recorded. To a terminal they are queued again: nothing is typed twice
    /// there. A session without one may have taken the message.
    pub fn try_open(home: &BotHome, now: u64) -> io::Result<Option<Self>> {
        let state = home.state_dir();
        create_private_dir(&state)?;
        let Some(lock) = FileLock::try_acquire(&state.join("lock"))? else {
            return Ok(None);
        };
        create_private_dir(&state.join("messages"))?;
        create_private_dir(&state.join("rooms"))?;
        let timeline = Arc::new(Timeline::open(state.join("timeline"), Arc::new(Events::new(run_id(now)))));
        let mut store = Self {
            home: home.clone(),
            logs: BTreeMap::new(),
            rooms: Rooms::open(state.join("rooms"))?,
            changes: Changes::open(state.join("changes"))?,
            tasks: Tasks::open(state.join("tasks"))?,
            routines: Routines::open(state.join("routines"))?,
            channels: Channels::open(state.join("channels"), now, Some(timeline.clone()))?,
            drafts: Drafts::open(state.join("drafts.jsonl"), timeline.clone())?,
            work: WorkTree::open(state.join("work.jsonl"))?,
            timeline,
            _lock: lock,
        };
        for id in registry::trashed(home)? {
            // The log of an id in use again is the new bot's: creating it
            // dropped the old one (see `finish_deletion`).
            if !registry::exists(home, &id)? {
                store.remove_bot(&id, now)?;
            }
            registry::empty_trash(home, &id)?;
        }
        for entry in fs::read_dir(state.join("messages"))? {
            let name = entry?.file_name();
            let Some(bot) = name.to_str().and_then(|name| name.strip_suffix(".jsonl")) else {
                continue;
            };
            if validate_bot_id(bot).is_ok() {
                let log = store.replay(bot)?;
                store.logs.insert(bot.to_owned(), log);
            }
        }
        store.catch_up(now);
        store.recover(now)?;
        Ok(Some(store))
    }

    /// Brings the timelines up to the logs: all of a log from before there
    /// were timelines, and lines that a crash kept from being mirrored. Not
    /// being able to leaves a chat without them until the next start.
    fn catch_up(&self, now: u64) {
        let at = &time::rfc3339(now);
        self.timeline.quiet(true);
        for (bot, log) in &self.logs {
            let conv = bot_conv(bot);
            let mirrored = self.timeline.mirrored(&conv);
            if log.next_seq.saturating_sub(1) <= mirrored {
                continue;
            }
            // As they stood before each line, to tell what a line changed.
            let mut was: HashMap<String, Was> = HashMap::new();
            let mut open: Vec<String> = Vec::new();
            let caught = read_lines(&self.path(bot), |line| {
                // The marker of a compaction is of lines that were mirrored long ago.
                let LogLine::Entry(entry) = log_line(line)? else { return Ok(()) };
                let message = &entry.message;
                if entry.seq > mirrored
                    && let Err(e) = self.timeline.mirror(bot, &entry, was.get(&message.message_id), &open, &Shows::Bubble, None, None)
                {
                    return Err(serde::de::Error::custom(e));
                }
                match (entry.event, message.kind) {
                    (Event::Sent, _) => {}
                    (Event::Replied, Kind::Choice) => open.push(message.message_id.clone()),
                    (Event::Replied, _) => {}
                    (event, kind) => {
                        if event == Event::Queued && kind == Kind::Choice {
                            open.retain(|id| Some(id) != message.client_id.as_ref());
                        } else if event == Event::Queued && kind == Kind::Message {
                            open.clear();
                        }
                        was.insert(message.message_id.clone(), (message.state, message.last_error.clone()));
                    }
                }
                Ok(())
            });
            if let Err(e) = caught {
                eprintln!("nightherd-botd: cannot bring the timeline of {bot} up to its log: {e}");
            }
        }
        for room in self.rooms.list() {
            let conv = room_conv(&room.id);
            let mirrored = self.timeline.mirrored(&conv);
            let messages = self.rooms.messages(&room.id).unwrap_or_default();
            for message in messages.iter().filter(|message| message.seq > mirrored) {
                if let Err(e) = self.timeline.mirror_room(&room.id, message) {
                    eprintln!("nightherd-botd: cannot bring the timeline of the room {} up to its log: {e}", room.id);
                    break;
                }
            }
            // What the person edited or deleted there, if a crash kept the chat from following.
            let changed: Vec<_> = messages.iter().filter(|message| message.edited || message.deleted).collect();
            let entries = match changed.is_empty() {
                true => Vec::new(),
                false => self.timeline.entries(&conv).unwrap_or_default(),
            };
            for message in changed {
                let id = crate::timeline::message_entry(&message.message_id);
                let Some(entry) = entries.iter().find(|entry| entry.id == id) else { continue };
                let followed = if message.deleted && entry.body["deleted"] != true {
                    let patch = serde_json::json!({ "deleted": true });
                    self.timeline.change(&conv, &id, patch, at, crate::timeline::DELETED, serde_json::Value::Null).and_then(|()| self.timeline.scrub(&conv, &id))
                } else if !message.deleted && entry.body["text"] != message.text.as_str() {
                    let patch = serde_json::json!({ "text": message.text, "edited": true });
                    self.timeline.change(&conv, &id, patch, at, crate::timeline::EDITED, serde_json::Value::Null)
                } else {
                    Ok(())
                };
                if let Err(e) = followed {
                    eprintln!("nightherd-botd: cannot bring the timeline of the room {} up to its log: {e}", room.id);
                }
            }
        }
        self.timeline.quiet(false);
    }

    /// Whether some process owns the store of `home` now.
    pub fn in_use(home: &BotHome) -> bool {
        matches!(FileLock::try_acquire(&home.state_dir().join("lock")), Ok(None))
    }

    fn path(&self, bot: &str) -> PathBuf {
        let messages = self.home.state_dir().join("messages");
        messages.join(format!("{bot}.jsonl"))
    }

    fn replay(&self, bot: &str) -> io::Result<Log> {
        let mut log = Log::default();
        // Messages that a line still has words of.
        let mut worded: HashSet<String> = HashSet::new();
        let mut left: Vec<String> = Vec::new();
        read_lines(&self.path(bot), |line| {
            let entry = match log_line(line)? {
                LogLine::Entry(entry) => *entry,
                LogLine::Marker(marker) => {
                    log.carry(*marker);
                    return Ok(());
                }
            };
            let message = &entry.message;
            if entry.event == Event::Deleted && worded.contains(&message.message_id) {
                left.push(message.message_id.clone());
            } else if !message.text.is_empty() || !message.attachments.is_empty() {
                worded.insert(message.message_id.clone());
            }
            log.apply(bot, entry);
            Ok(())
        })?;
        // A crash came between a deletion and taking the words out of the lines before it.
        for id in left {
            self.scrub(bot, &id)?;
        }
        Ok(log)
    }

    /// Rewrites the lines of a bot's log that `change` changes. Only for
    /// what must not stay: the log is otherwise only added to.
    fn rewrite(&self, bot: &str, mut change: impl FnMut(&mut serde_json::Value) -> bool) -> io::Result<()> {
        let path = self.path(bot);
        let (mut lines, mut changed) = (Vec::new(), false);
        read_lines(&path, |raw| {
            let mut line: serde_json::Value = match serde_json::from_slice(raw) {
                Ok(line) => line,
                Err(e) => {
                    lines.extend_from_slice(raw);
                    return Err(e);
                }
            };
            match change(&mut line) {
                true => {
                    changed = true;
                    lines.extend_from_slice(format!("{line}\n").as_bytes());
                }
                false => lines.extend_from_slice(raw),
            }
            Ok(())
        })?;
        if changed { write_atomic(&path, &lines) } else { Ok(()) }
    }

    /// Takes the words and files of a deleted message out of every line of the log.
    fn scrub(&self, bot: &str, message_id: &str) -> io::Result<()> {
        self.rewrite(bot, |line| {
            let Some(message) = line["message"].as_object_mut().filter(|m| m["message_id"] == message_id) else {
                return false;
            };
            let had = ["text", "attachments", "choice"].iter().filter(|key| message.remove(**key).is_some()).count() > 0;
            let marked = message.insert("deleted".into(), true.into()) != Some(true.into());
            had || marked
        })
    }

    fn recover(&mut self, now: u64) -> io::Result<()> {
        let stuck: Vec<(String, String, bool)> = self
            .logs
            .iter()
            .flat_map(|(bot, log)| {
                let stuck = log.messages.iter().filter(|m| m.state == State::Delivering);
                stuck.map(|m| (bot.clone(), m.message_id.clone(), m.session))
            })
            .collect();
        for (bot, id, session) in stuck {
            if session {
                self.change(&bot, &id, Event::Uncertain, now, |m| {
                    m.state = State::Failed;
                    m.next_attempt_ms = None;
                    m.last_error = Some(UNCERTAIN.into());
                })?;
                continue;
            }
            self.change(&bot, &id, Event::Recovered, now, |m| {
                m.state = State::Queued;
                m.next_attempt_ms = None;
                m.last_error = Some("the daemon stopped during delivery".into());
            })?;
        }
        Ok(())
    }

    /// Appends one line, then applies it. On an error neither the file nor memory changed.
    fn append(&mut self, bot: &str, event: Event, message: Message, now: u64) -> io::Result<()> {
        self.append_shown(bot, event, message, now, &Shows::Bubble, None)
    }

    /// The same, with how an answer shows in the timeline and how it got here.
    fn append_shown(&mut self, bot: &str, event: Event, message: Message, now: u64, shows: &Shows, via: Option<&str>) -> io::Result<()> {
        let mut entry = HistoryEntry {
            seq: self.logs.get(bot).map_or(1, |log| log.next_seq.max(1)),
            at: time::rfc3339(now),
            event,
            message,
        };
        // An edit's line has the new text, and nothing else that the first line has.
        if !matches!(event, Event::Queued | Event::Sent | Event::Replied | Event::Edited) {
            entry.message.text = String::new();
        }
        if !matches!(event, Event::Queued | Event::Sent | Event::Replied) {
            entry.message.choice = None;
            entry.message.attachments = Vec::new();
        }
        append_line(&self.path(bot), &serde_json::to_vec(&entry)?)?;
        // The turn of an answer that does not say which it ends: the one under way.
        let names = event != Event::Replied || entry.message.client_id.is_some();
        let turn = if names { None } else { self.turn_now(bot).and_then(|turn| turn.message_id) };
        let log = self.logs.entry(bot.to_owned()).or_default();
        // As it stood before, for the timeline: what this line changed.
        let changes = !matches!(event, Event::Sent | Event::Replied);
        let known = log.messages.iter().rfind(|m| changes && m.message_id == entry.message.message_id);
        let was: Option<Was> = known.map(|m| (m.state, m.last_error.clone()));
        let open: Vec<String> = log.open.iter().map(|(asked, _)| asked.message_id.clone()).collect();
        // The line is written. A timeline that cannot follow is caught up at the next start.
        if let Err(e) = self.timeline.mirror(bot, &entry, was.as_ref(), &open, shows, via, turn.as_deref()) {
            eprintln!("nightherd-botd: cannot add to the timeline of {bot}: {e}");
        }
        let log = self.logs.entry(bot.to_owned()).or_default();
        log.apply(bot, entry);
        Ok(())
    }

    /// Queues a message, or returns the one already stored under the same
    /// `message_id`, or `client_id` from the same sender, with `true`.
    pub fn enqueue(&mut self, new: NewMessage, now: u64) -> io::Result<(Message, bool)> {
        self.enqueue_within(new, now, MAX_TEXT_BYTES)
    }

    /// The same for a text of up to `max` bytes: more than a terminal takes fits
    /// a session without one.
    pub fn enqueue_within(
        &mut self,
        new: NewMessage,
        now: u64,
        max: usize,
    ) -> io::Result<(Message, bool)> {
        self.enqueue_attached(new, Vec::new(), now, max)
    }

    /// The same for a message that files come with. Such a message needs no text.
    pub fn enqueue_attached(
        &mut self,
        new: NewMessage,
        attachments: Vec<Attachment>,
        now: u64,
        max: usize,
    ) -> io::Result<(Message, bool)> {
        validate_bot_id(&new.bot)?;
        validate_attached(&new.text, attachments.len(), max)?;
        for key in [&new.message_id, &new.client_id].into_iter().flatten() {
            let room = new.kind == Kind::Room;
            validate_key(key, if room { MAX_ROOM_KEY_BYTES } else { MAX_KEY_BYTES })?;
        }
        let known = self.messages(&new.bot).iter().find(|m| {
            new.message_id.as_ref() == Some(&m.message_id)
                || (new.client_id.is_some()
                    && (&new.client_id, new.kind, &new.from) == (&m.client_id, m.kind, &m.from))
        });
        // One whose lines went with a compaction is still a repeat. What it said is gone, and it is not noted again.
        let gone = self.logs.get(&new.bot).filter(|_| known.is_none()).and_then(|log| {
            log.gone.iter().rfind(|gone| {
                new.message_id.as_ref() == Some(&gone.id)
                    || (new.client_id.is_some() && (&new.client_id, new.kind, &new.from) == (&gone.client_id, gone.kind, &gone.from))
            })
        });
        if let Some(gone) = gone {
            return Ok((gone.message(&new.bot), true));
        }
        let (message, duplicate) = match known {
            Some(message) => (message.clone(), true),
            None => {
                let id = new.message_id.unwrap_or_else(|| new_message_id(now));
                let (origin_conv, work_tree) = match new.origin {
                    Some(origin) => (Some(origin.origin_conv), Some(origin.work_tree)),
                    None => (None, None),
                };
                let message = Message {
                    client_id: new.client_id,
                    trail: new.trail,
                    origin_conv,
                    work_tree,
                    hand_off: new.hand_off,
                    attachments,
                    ..Message::new(id, new.kind, new.from, new.bot.clone(), new.text, now)
                };
                self.append(&new.bot, Event::Queued, message.clone(), now)?;
                (message, false)
            }
        };
        // Also on a repeat: a crash may have come between the two logs.
        if matches!(message.kind, Kind::Dm | Kind::Question)
            && !self
                .logs
                .get(&message.from)
                .is_some_and(|log| log.sent.contains(&message.message_id))
        {
            let sender = message.from.clone();
            self.append(&sender, Event::Sent, message.clone(), now)?;
        }
        Ok((message, duplicate))
    }

    /// Records what `bot` answered, or the error its turn ended in. It is for
    /// reading only and never queued. `false` if that id is recorded already.
    pub fn reply(&mut self, bot: &str, new: NewReply, now: u64) -> io::Result<(String, bool)> {
        let NewReply { id, text, failed, turn, by_routine, screen, shows, via, room } = new;
        validate_bot_id(bot)?;
        validate_length(&text, MAX_REPLY_BYTES)?;
        let id = id.unwrap_or_else(|| new_message_id(now));
        validate_message_id(&id)?;
        if self.logs.get(bot).is_some_and(|log| log.replies.contains(&id)) {
            return Ok((id, false));
        }
        let told = self.logs.get_mut(bot).filter(|_| !by_routine).and_then(|log| log.turn.take());
        let kind = if by_routine { Kind::Routine } else { Kind::Reply };
        let message = Message {
            client_id: turn.or(told).map(|turn| turn.key()),
            state: if failed { State::Failed } else { State::Delivered },
            screen,
            room,
            ..Message::new(id.clone(), kind, bot.to_owned(), USER.into(), text, now)
        };
        self.append_shown(bot, Event::Replied, message, now, &shows, via)?;
        Ok((id, true))
    }

    /// Whether an answer of `bot` with this id is recorded already.
    pub fn replied(&self, bot: &str, id: &str) -> bool {
        self.logs.get(bot).is_some_and(|log| log.replies.contains(id))
    }

    /// Records something the daemon tells the person in the chat of `bot`.
    /// `false` if that id is recorded already.
    pub fn notice(&mut self, bot: &str, id: &str, text: &str, now: u64) -> io::Result<bool> {
        validate_bot_id(bot)?;
        validate_message_id(id)?;
        if self
            .logs
            .get(bot)
            .is_some_and(|log| log.replies.contains(id))
        {
            return Ok(false);
        }
        let message = Message {
            state: State::Delivered,
            ..Message::new(
                id.to_owned(),
                Kind::Notice,
                bot.to_owned(),
                USER.into(),
                text.to_owned(),
                now,
            )
        };
        self.append(bot, Event::Replied, message, now)?;
        Ok(true)
    }

    /// The end of what the person and `bot` said to each other, oldest first, as
    /// `(who, text)` with `person` or `you` for who. For a session that begins
    /// without what its harness remembers. Not `except`, which it is about to read.
    pub fn recent(&self, bot: &str, except: &str) -> io::Result<Vec<(&'static str, String)>> {
        let mut said = Vec::new();
        for entry in self.history(bot, RECENT_ENTRIES, None)? {
            let message = entry.message;
            let who = match (entry.event, message.kind) {
                (Event::Queued, Kind::Message) if message.message_id != except => "person",
                (Event::Replied, Kind::Reply) if message.state != State::Failed => "you",
                _ => continue,
            };
            // What still waits it reads itself, and what the person deleted nobody reads again.
            let now = self.get(bot, &message.message_id);
            if who == "person" && now.is_none_or(|m| m.state != State::Delivered || m.deleted) {
                continue;
            }
            // As the person left it, if they changed it since.
            let message = match now.filter(|_| who == "person") {
                Some(now) => now.clone(),
                None => message,
            };
            let mut text: String = message.text.chars().take(RECENT_EACH_CHARS).collect();
            if text.len() < message.text.len() {
                text.push('…');
            }
            // The files that came with it are still where the bot reads them.
            if !message.attachments.is_empty() {
                let blobs = Blobs::of(&self.home);
                let files = message.attachments.iter().map(|file| {
                    format!("{} at {}", file.line(), blobs.place_for(bot, file).display())
                });
                let files = files.collect::<Vec<_>>().join("; ");
                let gap = if text.is_empty() { "" } else { "\n" };
                text = format!("{text}{gap}[attached: {files}]");
            }
            said.push((who, text));
        }
        let mut bytes = 0;
        let fitting = said.iter().rev().take(RECENT_SAID).take_while(|(_, text)| {
            bytes += text.len();
            bytes <= RECENT_BYTES
        });
        let from = said.len() - fitting.count();
        Ok(said.split_off(from))
    }

    /// The oldest message of the person that waits. It changes the direction of
    /// work under way, before what else waits.
    pub fn next_of_person(&self, bot: &str) -> Option<&Message> {
        self.messages(bot)
            .iter()
            .find(|m| m.kind == Kind::Message && m.state == State::Queued)
    }

    /// Records a question of `bot` to the person, which is open until they
    /// answer it, pass it over, or write something else. Returns its id, and
    /// `false` if it is recorded already, or the same one is open.
    pub fn ask(&mut self, bot: &str, id: Option<String>, question: &str, choice: Choice, now: u64) -> io::Result<(String, bool)> {
        self.ask_for(bot, None, id, question, choice, now)
    }

    /// The same for a question that `task`, a subagent of `bot`, asks: it
    /// shows in the bot's chat, and its answer is the subagent's.
    pub fn ask_for(&mut self, bot: &str, task: Option<&str>, id: Option<String>, question: &str, choice: Choice, now: u64) -> io::Result<(String, bool)> {
        self.ask_as(bot, task, None, id, question, choice, now)
    }

    /// The same for a question that `bot` asks while it works for another
    /// bot: it is the bot's own, and says in which conversation the person
    /// sees it too (see [`Message::relayed_to`]).
    pub fn ask_relayed(&mut self, bot: &str, conv: &str, id: Option<String>, question: &str, choice: Choice, now: u64) -> io::Result<(String, bool)> {
        self.ask_as(bot, None, Some(conv), id, question, choice, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn ask_as(&mut self, bot: &str, task: Option<&str>, relayed_to: Option<&str>, id: Option<String>, question: &str, choice: Choice, now: u64) -> io::Result<(String, bool)> {
        validate_bot_id(bot)?;
        validate_text(question)?;
        id.as_deref().map_or(Ok(()), validate_message_id)?;
        if let Some(id) = self.asked(bot, id.as_deref(), question, &choice) {
            return Ok((id, false));
        }
        let id = id.unwrap_or_else(|| new_message_id(now));
        let message = Message {
            choice: Some(choice),
            state: State::Delivered,
            // What somebody outside began stays so, also with the person's answer.
            trail: match task {
                Some(task) => self.tasks.find(task).is_some_and(|task| task.outside),
                None => self.outside(bot),
            }
            .then_some(Trail { chain: 0, outside: true }),
            task: task.map(str::to_owned),
            relayed_to: relayed_to.map(str::to_owned),
            ..Message::new(id.clone(), Kind::Choice, bot.to_owned(), USER.into(), question.to_owned(), now)
        };
        self.append(bot, Event::Replied, message, now)?;
        Ok((id, true))
    }

    /// The id of such a question, if it is recorded already or the same one is open.
    pub fn asked(&self, bot: &str, id: Option<&str>, question: &str, choice: &Choice) -> Option<String> {
        if let Some(id) = id.filter(|id| self.logs.get(bot).is_some_and(|log| log.replies.contains(*id))) {
            return Some(id.to_owned());
        }
        let same = self.open(bot).find(|m| m.text == question && m.choice.as_ref() == Some(choice))?;
        Some(same.message_id.clone())
    }

    /// Questions of `bot` to the person that are open, oldest first.
    pub fn open(&self, bot: &str) -> impl Iterator<Item = &Message> {
        self.logs.get(bot).into_iter().flat_map(|log| log.open.iter().map(|(m, _)| m))
    }

    /// Those of all bots that also show where the work began (see [`Message::relayed_to`]).
    pub fn relayed_open(&self) -> impl Iterator<Item = &Message> {
        let open = self.logs.values().flat_map(|log| log.open.iter().map(|(m, _)| m));
        open.filter(|m| m.relayed_to.is_some())
    }

    /// Those of all bots that the person was not told of yet.
    pub fn open_untold(&self) -> impl Iterator<Item = &Message> {
        self.logs.values().flat_map(|log| log.open.iter().filter(|(_, told)| !told).map(|(m, _)| m))
    }

    pub fn told_open(&mut self, id: &str) {
        let open = self.logs.values_mut().flat_map(|log| log.open.iter_mut());
        open.filter(|(m, _)| m.message_id == id).for_each(|(_, told)| *told = true);
    }

    /// Queues what the person picked of an open question's options, by their
    /// places. Nothing means that they passed it over. `None` when it is not open.
    pub fn pick(&mut self, bot: &str, id: &str, picked: Vec<usize>, now: u64) -> io::Result<Option<Message>> {
        let Some(asked) = self.open(bot).find(|m| m.message_id == id).cloned() else { return Ok(None) };
        let offered = asked.choice.unwrap_or_default();
        let labels: Vec<_> = picked.iter().filter_map(|n| offered.options.get(*n)).map(|offer| offer.label.as_str()).collect();
        let text = if labels.is_empty() { "Skipped".to_owned() } else { labels.join(", ") };
        let message = Message {
            client_id: Some(asked.message_id),
            choice: Some(Choice { question: asked.text, picked, ..offered }),
            trail: asked.trail,
            task: asked.task,
            relayed_to: asked.relayed_to,
            ..Message::new(new_message_id(now), Kind::Choice, USER.into(), bot.to_owned(), text, now)
        };
        self.append(bot, Event::Queued, message.clone(), now)?;
        Ok(Some(message))
    }

    /// What the person answered to a question that is no longer open, unless in their own words.
    pub fn picked(&self, bot: &str, id: &str) -> Option<&Message> {
        self.messages(bot).iter().find(|m| m.kind == Kind::Choice && m.client_id.as_deref() == Some(id))
    }

    /// The message that began the bot's present turn: the one its harness
    /// names, or else the last one typed in. None if it was something else,
    /// such as the person typing.
    fn began(&self, bot: &str) -> Option<&Message> {
        let log = self.logs.get(bot)?;
        match log.turn.as_ref().filter(|_| !log.turn_over && !log.unnamed) {
            Some(turn) => log.typed().find(|m| Some(&m.message_id) == turn.message_id.as_ref()),
            None => log.typed().max_by_key(|m| &m.updated_at),
        }
    }

    /// The message that began the bot's present turn, and whether somebody
    /// outside may have begun it: for what the turn may write to memory (see
    /// `service::memory`). As [`Store::began`], but what the daemon told the
    /// person in the chat is no turn. None when nothing of the daemon's began
    /// it, such as the person typing in the bot's terminal.
    pub fn turn_origin(&self, bot: &str) -> Option<(&Message, bool)> {
        let log = self.logs.get(bot)?;
        let began = match log.turn.as_ref().filter(|_| !log.turn_over && !log.unnamed) {
            Some(turn) => log.typed().find(|m| Some(&m.message_id) == turn.message_id.as_ref()),
            None => log.typed().filter(|m| m.kind != Kind::Notice).max_by_key(|m| &m.updated_at),
        };
        began.map(|message| (message, self.is_from_outside(message)))
    }

    /// The message that began the bot's present turn as its harness named it,
    /// if something else was typed in since: a turn that is no longer only
    /// what began it. The message is None when the daemon did not send it.
    pub fn mixed_turn(&self, bot: &str) -> Option<Option<String>> {
        let log = self.logs.get(bot)?;
        let turn = log.turn.as_ref().filter(|turn| !log.turn_over && turn.mixed)?;
        Some(turn.message_id.clone())
    }

    /// Everything that the bot was given from the message `first` on, each
    /// with whether somebody outside may have begun it: what a turn that
    /// took in more than one message is made of. Nothing when `first` is
    /// not a message that the bot has read.
    pub fn taken_since(&self, bot: &str, first: &str) -> Vec<(&Message, bool)> {
        let Some(log) = self.logs.get(bot) else { return Vec::new() };
        let Some(began) = log.typed().find(|m| m.message_id == first) else { return Vec::new() };
        let taken = log.typed().filter(|m| m.kind != Kind::Notice && m.updated_at >= began.updated_at);
        taken.map(|message| (message, self.is_from_outside(message))).collect()
    }

    /// The turn that an answer the bot hands in itself belongs to: the one its
    /// harness named, or else the one the last message typed in began.
    pub fn turn_now(&self, bot: &str) -> Option<Turn> {
        let named = self.logs.get(bot).and_then(|log| log.turn.clone());
        named.or_else(|| self.began(bot).map(|message| Turn { message_id: Some(message.message_id.clone()), mixed: false }))
    }

    /// Whether a message may come from somebody outside (see `channels`), also
    /// through other bots and jobs.
    fn is_from_outside(&self, message: &Message) -> bool {
        match message.kind {
            Kind::Channel => true,
            Kind::Room => message.client_id.as_ref().is_some_and(|key| self.rooms.from_outside(key)),
            Kind::Task => self.tasks.find(&message.from).is_some_and(|task| task.outside),
            _ => message.trail.is_some_and(|trail| trail.outside),
        }
    }

    /// Whether a message may come from outside: what it begins is asked about.
    pub fn from_outside(&self, message: &Message) -> bool {
        self.is_from_outside(message)
    }

    /// Whether what the bot does now may.
    pub fn outside(&self, bot: &str) -> bool {
        self.began(bot).is_some_and(|message| self.is_from_outside(message))
    }

    /// Whether a message is the run of a routine, or the report of a
    /// subagent that was started in one: what it begins runs by itself, with
    /// nobody there who asked for it.
    pub fn by_routine(&self, message: &Message) -> bool {
        match message.kind {
            Kind::Routine => true,
            Kind::Task => self.tasks.find(&message.from).is_some_and(|task| task.in_routine()),
            _ => false,
        }
    }

    /// Whether anything did since the bot last looked back at its turns.
    pub fn outside_lately(&self, bot: &str) -> bool {
        let Some(log) = self.logs.get(bot) else { return false };
        let last = log.typed().filter(|m| m.kind == Kind::Reflection).map(|m| &m.updated_at).max();
        log.typed().any(|m| Some(&m.updated_at) > last && self.is_from_outside(m))
    }

    /// What leads to the bot's present turn, as far as the daemon began it.
    pub fn trail(&self, bot: &str) -> Trail {
        let Some(began) = self.began(bot) else { return Trail::default() };
        let chain = match began.kind {
            // One more than the job it was told about.
            Kind::Task => self.tasks.find(&began.from).map_or(0, |task| task.chain + 1),
            _ => began.trail.map_or(0, |trail| trail.chain),
        };
        Trail { chain, outside: self.is_from_outside(began) }
    }

    /// Questions between bots that the asking one was told nothing of yet,
    /// and jobs handed over whose result was not told where the work began.
    pub fn questions(&self) -> impl Iterator<Item = &Message> {
        let asked = self.logs.values().flat_map(|log| log.messages.iter().filter(|m| m.kind == Kind::Question));
        asked.filter(|m| !self.logs.get(&m.from).is_some_and(|log| log.told.contains(&m.message_id)))
    }

    /// The harness is about to begin a turn, or was told more during one.
    pub fn prompted(&mut self, bot: &str, message_id: Option<String>) {
        let log = self.logs.entry(bot.to_owned()).or_default();
        let over = std::mem::take(&mut log.turn_over);
        // Right after a delivery it can only be that one. Another name is part of what somebody wrote.
        let typed = log.typed().max_by_key(|m| &m.updated_at).map(|m| &m.message_id);
        let message_id = message_id.filter(|id| !over || Some(id) == typed);
        match &mut log.turn {
            Some(turn) if !over && (turn.message_id.is_some() || log.unnamed) && message_id.is_none() => turn.mixed = true,
            turn => {
                log.unnamed = over && message_id.is_none();
                *turn = Some(Turn { message_id, mixed: false });
            }
        }
    }

    /// Records one change to a message. One that would queue a revoked message
    /// again, or give up on it, cancels it.
    pub fn change(
        &mut self,
        bot: &str,
        message_id: &str,
        mut event: Event,
        now: u64,
        change: impl FnOnce(&mut Message),
    ) -> io::Result<Message> {
        let mut message = self.get(bot, message_id).cloned().ok_or_else(|| no_message(bot, message_id))?;
        change(&mut message);
        if matches!(message.state, State::Queued | State::Failed) && message.revoked.is_some() {
            event = Event::Cancelled;
            message.state = State::Cancelled;
            message.next_attempt_ms = None;
            message.last_error = message.revoked.clone();
        }
        message.updated_at = time::rfc3339(now);
        self.append(bot, event, message.clone(), now)?;
        Ok(message)
    }

    /// The person changed the text of a message. One that still waits is
    /// read as it is now; one that was read keeps its place and its state.
    pub fn edit(&mut self, bot: &str, message_id: &str, text: String, now: u64) -> io::Result<Message> {
        let mut message = self.get(bot, message_id).cloned().ok_or_else(|| no_message(bot, message_id))?;
        // Checked here, where the lock is held: an edit that comes after the
        // deletion would put the words back.
        if message.deleted {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("the message {message_id:?} was deleted")));
        }
        message.text = text;
        message.edited = true;
        // Not `updated_at`: the last message typed in is found by it.
        self.append(bot, Event::Edited, message.clone(), now)?;
        Ok(message)
    }

    /// The person took a message back. One that still waits is cancelled.
    /// What it said is taken out of the log, also out of the lines before.
    pub fn delete(&mut self, bot: &str, message_id: &str, now: u64) -> io::Result<Message> {
        let mut message = self.get(bot, message_id).cloned().ok_or_else(|| no_message(bot, message_id))?;
        // Twice is once.
        if message.deleted {
            return Ok(message);
        }
        message.text = String::new();
        message.attachments = Vec::new();
        message.choice = None;
        message.deleted = true;
        if message.state == State::Queued {
            message.state = State::Cancelled;
            message.next_attempt_ms = None;
            message.last_error = Some(DELETED.into());
        }
        self.append(bot, Event::Deleted, message.clone(), now)?;
        self.scrub(bot, message_id)?;
        Ok(message)
    }

    /// Takes what a deleted message of a room said out of what the room told
    /// its bots around later messages: `quoted` rewrites such a text, or
    /// leaves it. Returns nothing: a text that cannot be rewritten stays.
    pub fn unquote(&mut self, room: &str, quoted: impl Fn(&str) -> Option<String>) -> io::Result<()> {
        let prefix = delivery_prefix(room);
        let bots: Vec<String> = self.logs.keys().cloned().collect();
        for bot in bots {
            let mut changed: HashMap<String, String> = HashMap::new();
            let log = self.logs.get_mut(&bot).expect("just listed");
            for message in log.messages.iter_mut().filter(|m| m.kind == Kind::Room) {
                let from_room = message.client_id.as_ref().is_some_and(|key| key.starts_with(&prefix));
                if let Some(text) = quoted(&message.text).filter(|_| from_room) {
                    message.text.clone_from(&text);
                    changed.insert(message.message_id.clone(), text);
                }
            }
            if changed.is_empty() {
                continue;
            }
            self.rewrite(&bot, |line| {
                let message = &mut line["message"];
                let text = message["message_id"].as_str().and_then(|id| changed.get(id));
                match text.filter(|_| message["text"].is_string()) {
                    Some(text) => {
                        message["text"] = text.as_str().into();
                        true
                    }
                    None => false,
                }
            })?;
        }
        Ok(())
    }

    pub fn messages(&self, bot: &str) -> &[Message] {
        self.logs.get(bot).map_or(&[], |log| &log.messages)
    }

    pub fn get(&self, bot: &str, message_id: &str) -> Option<&Message> {
        self.messages(bot)
            .iter()
            .find(|m| m.message_id == message_id)
    }

    /// The answer to a delivered message of a kind that waits for one.
    pub fn answer(&self, bot: &str, message_id: &str) -> Option<&Answer> {
        self.logs.get(bot)?.answers.get(message_id)
    }

    /// The oldest unfinished message: later ones wait for it, so a bot reads them in order.
    pub fn head(&self, bot: &str) -> Option<&Message> {
        self.messages(bot)
            .iter()
            .find(|m| matches!(m.state, State::Queued | State::Delivering))
    }

    /// Bots with something queued.
    pub fn pending_bots(&self) -> Vec<String> {
        let bots = self.logs.keys();
        bots.filter(|bot| self.head(bot).is_some())
            .cloned()
            .collect()
    }

    /// For one bot, or for all of them.
    pub fn counts(&self, bot: Option<&str>) -> Counts {
        let mut counts = Counts::default();
        for (id, log) in &self.logs {
            if bot.is_some_and(|bot| bot != id) {
                continue;
            }
            for message in &log.messages {
                *match message.state {
                    State::Queued => &mut counts.queued,
                    State::Delivering => &mut counts.delivering,
                    State::Delivered => &mut counts.delivered,
                    State::Failed => &mut counts.failed,
                    State::Cancelled => &mut counts.cancelled,
                } += 1;
            }
        }
        counts
    }

    /// The newest `limit` entries with `seq` below `before`, oldest first.
    pub fn history(
        &self,
        bot: &str,
        limit: usize,
        before: Option<u64>,
    ) -> io::Result<Vec<HistoryEntry>> {
        let file = match fs::File::open(self.path(bot)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut entries = Vec::new();
        for line in BufReader::new(file).split(b'\n') {
            let entry = serde_json::from_slice::<HistoryEntry>(&line?).ok();
            entries.extend(entry.filter(|entry| before.is_none_or(|before| entry.seq < before)));
        }
        entries.drain(..entries.len().saturating_sub(limit));
        // Whatever a line still has of a message that was deleted since is not read again.
        for entry in &mut entries {
            let gone = !matches!(entry.event, Event::Sent | Event::Replied) && self.get(bot, &entry.message.message_id).is_some_and(|m| m.deleted);
            if gone {
                entry.message.text = String::new();
                entry.message.attachments = Vec::new();
                entry.message.choice = None;
                entry.message.deleted = true;
            }
        }
        Ok(entries)
    }

    /// What the marker of a bot's log says of the part that went with
    /// compactions: how many lines and messages, and from when to when. None
    /// for a log that never was compacted.
    pub fn compacted(&self, bot: &str) -> Option<serde_json::Value> {
        let carried = self.logs.get(bot)?.carried.as_ref()?;
        Some(serde_json::json!({ "lines": carried.lines, "messages": carried.messages, "first_at": carried.first_at, "through_at": carried.through_at }))
    }

    /// Makes a bot's log shorter (see `compact`): its oldest lines go, as
    /// far as they are older than the policy keeps and nothing after them,
    /// and nothing that still waits, is about the same message. A marker in
    /// their place carries what replaying them gave. With `force` also a log
    /// that is not over the policy's limits. None when nothing could go.
    pub fn compact_log(&mut self, bot: &str, now: u64, policy: &Policy, force: bool) -> io::Result<Option<Trimmed>> {
        let path = self.path(bot);
        let Some(log) = self.logs.get(bot) else { return Ok(None) };
        if !path.exists() || !(force || compact::over(&path, policy)) {
            return Ok(None);
        }
        let (bytes_before, lines_before) = compact::measure(&path)?;
        let mut lines: Vec<(Vec<u8>, Option<LogLine>)> = Vec::new();
        read_lines(&path, |raw| {
            // A line that cannot be read is skipped by every reader: it goes with the lines around it.
            lines.push((raw.to_vec(), log_line(raw).ok()));
            Ok(())
        })?;
        // From the first to the last line that each message, and each thing the bot sent or answered, has.
        let mut spans: HashMap<(char, String), (usize, usize)> = HashMap::new();
        for (place, (_, line)) in lines.iter().enumerate() {
            let Some(LogLine::Entry(entry)) = line else { continue };
            for key in line_keys(entry) {
                spans.entry(key).or_insert((place, place)).1 = place;
            }
        }
        // What still matters however old it is: what waits, what the turn under way is about, and questions
        // of other bots that were not told their answer yet.
        let mut needed: HashSet<(char, String)> = HashSet::new();
        let message = |id: &str| ('m', id.to_owned());
        needed.extend(log.messages.iter().filter(|m| matches!(m.state, State::Queued | State::Delivering)).map(|m| message(&m.message_id)));
        needed.extend(log.asked.as_deref().map(message));
        needed.extend(log.turn.as_ref().and_then(|turn| turn.message_id.as_deref()).map(message));
        needed.extend(log.open.iter().map(|(asked, _)| ('r', asked.message_id.clone())));
        needed.extend(log.typed().max_by_key(|m| &m.updated_at).map(|m| message(&m.message_id)));
        needed.extend(log.typed().filter(|m| m.kind != Kind::Notice).max_by_key(|m| &m.updated_at).map(|m| message(&m.message_id)));
        let untold = |m: &&Message| m.kind == Kind::Question && !self.logs.get(&m.from).is_some_and(|asker| asker.told.contains(&m.message_id));
        needed.extend(log.messages.iter().filter(untold).map(|m| message(&m.message_id)));

        // Up to where lines are old enough, and are not among the newest.
        let cutoff = now.saturating_sub(policy.keep_ms);
        let recent = |line: &Option<LogLine>| match line {
            Some(LogLine::Entry(entry)) => time::parse(&entry.at).is_none_or(|at| at >= cutoff),
            _ => false,
        };
        let by_age = lines.iter().position(|(_, line)| recent(line)).unwrap_or(lines.len());
        let mut newest: HashSet<&(char, String)> = HashSet::new();
        let mut by_count = 0;
        for (place, (_, line)) in lines.iter().enumerate().rev() {
            let Some(LogLine::Entry(entry)) = line else { continue };
            if let Some((key, _)) = spans.get_key_value(&line_keys(entry)[0]) {
                newest.insert(key);
            }
            if newest.len() >= policy.keep_entries {
                by_count = place;
                break;
            }
        }
        let mut cut = by_age.min(by_count);
        // Nothing is cut in two: a message with a line after the cut stays whole, and so does what is needed.
        loop {
            let held = spans.iter().filter(|(key, (first, last))| *first < cut && (*last >= cut || needed.contains(*key)));
            let Some(first) = held.map(|(_, (first, _))| *first).min() else { break };
            cut = first;
        }
        let going = lines[..cut].iter().filter(|(_, line)| matches!(line, Some(LogLine::Entry(_)))).count();
        if going == 0 {
            return Ok(None);
        }

        // What replaying the part that goes gives: the marker carries it.
        let mut before = Log::default();
        let (mut sent, mut replies, mut told): (Vec<String>, Vec<String>, Vec<String>) = Default::default();
        let (mut first_at, mut through_at, mut seq) = (None, None, 0);
        for (_, line) in lines.drain(..cut) {
            match line {
                Some(LogLine::Marker(marker)) => {
                    let carried = &marker.compacted;
                    sent.extend(carried.sent.iter().cloned());
                    replies.extend(carried.replies.iter().cloned());
                    told.extend(carried.told.iter().cloned());
                    first_at = carried.first_at.clone();
                    seq = seq.max(marker.seq);
                    before.carry(*marker);
                }
                Some(LogLine::Entry(entry)) => {
                    let id = entry.message.message_id.clone();
                    match (entry.event, entry.message.kind) {
                        (Event::Sent, _) => sent.push(id),
                        (Event::Replied, _) => replies.push(id),
                        (Event::Queued, Kind::Answer) => told.extend(entry.message.client_id.clone()),
                        _ => {}
                    }
                    first_at = first_at.or_else(|| Some(entry.at.clone()));
                    through_at = Some(entry.at.clone());
                    seq = seq.max(entry.seq);
                    before.apply(bot, *entry);
                }
                None => {}
            }
        }
        // Only as long as the message at the other end is kept: then it can come up again.
        let kept = |kind: Option<Kind>| -> HashSet<&str> {
            let all = self.logs.values().flat_map(|log| log.messages.iter());
            all.filter(|m| kind.is_none_or(|kind| m.kind == kind)).map(|m| m.message_id.as_str()).collect()
        };
        let (messages, questions) = (kept(None), kept(Some(Kind::Question)));
        sent.retain(|id| messages.contains(id.as_str()));
        told.retain(|id| questions.contains(id.as_str()));
        let was = before.carried.take().unwrap_or_default();
        let mut keys = std::mem::take(&mut before.gone);
        let went: HashSet<String> = before.messages.iter().map(|m| m.message_id.clone()).collect();
        keys.extend(before.messages.iter().map(|m| Gone {
            id: m.message_id.clone(),
            client_id: m.client_id.clone(),
            kind: m.kind,
            from: m.from.clone(),
            state: m.state,
            at: m.created_at.clone(),
        }));
        let trimmed = went.len() as u64;
        let carried = Carried {
            lines: was.lines + going as u64,
            messages: was.messages + trimmed,
            first_at,
            through_at: through_at.or(was.through_at),
            delivered: before.turns.delivered,
            replied: before.turns.replied,
            reflecting: before.turns.reflecting,
            turn_over: before.turn_over,
            asked: before.asked.clone(),
            last: before.last.as_ref().map(|last| SaidLine { from: last.from.clone(), kind: last.kind, text: last.text.clone(), failed: last.failed, at: last.at.clone() }),
            sent: compact::newest(sent, MAX_CARRIED_KEYS),
            replies: compact::newest(replies, MAX_CARRIED_KEYS),
            told: compact::newest(told, MAX_CARRIED_KEYS),
            keys: compact::newest(keys, MAX_CARRIED_KEYS),
        };
        let marker = Marker { seq, at: time::rfc3339(now), compacted: carried.clone() };
        let mut text = serde_json::to_vec(&marker)?;
        text.push(b'\n');
        for (raw, _) in &lines {
            text.extend_from_slice(raw);
        }
        write_atomic(&path, &text)?;
        // The log in memory keeps what is not on record (the turn under way), so it is changed, not read again.
        let log = self.logs.get_mut(bot).expect("looked up above");
        log.messages.retain(|m| !went.contains(&m.message_id));
        log.answers.retain(|id, _| !went.contains(id));
        log.gone = carried.keys.clone();
        log.carried = Some(carried);
        Ok(Some(Trimmed {
            log: "messages",
            id: bot.to_owned(),
            bytes_before,
            bytes_after: text.len() as u64,
            lines_before,
            lines_after: lines.len() as u64 + 1,
            trimmed,
        }))
    }

    /// Compacts the logs and timelines of all bots and rooms, or of `only`
    /// this bot, and returns what each came to, with what could not be done.
    /// One file that fails does not keep the others from being looked at.
    pub fn compact(&mut self, only: Option<&str>, now: u64, policy: &Policy, force: bool) -> (Vec<Trimmed>, Vec<String>) {
        let (mut done, mut failed) = (Vec::new(), Vec::new());
        let mut note = |what: String, came: io::Result<Option<Trimmed>>| match came {
            Ok(trimmed) => done.extend(trimmed),
            Err(e) => failed.push(format!("{what}: {e}")),
        };
        let bots: Vec<String> = self.logs.keys().filter(|bot| only.is_none_or(|only| only == *bot)).cloned().collect();
        for bot in &bots {
            note(format!("the log of {bot}"), self.compact_log(bot, now, policy, force));
        }
        // A bot may have a timeline without a log: one that only ever was told things by the daemon.
        let chats: HashSet<String> = bots.into_iter().chain(only.map(str::to_owned)).collect();
        let chats = match only {
            Some(_) => chats,
            None => chats.into_iter().chain(registry::list(&self.home).map(|(bots, _)| bots.into_iter().map(|bot| bot.id).collect::<Vec<_>>()).unwrap_or_default()).collect(),
        };
        for bot in chats {
            let conv = bot_conv(&bot);
            note(format!("the timeline of {bot}"), self.timeline.compact(&conv, now, policy, force));
        }
        if only.is_none() {
            let rooms: Vec<String> = self.rooms.list().map(|room| room.id.clone()).collect();
            // A room's message stays as long as a bot's log has what was made of it.
            let logs = &self.logs;
            let kept = |bot: &str, delivery: &str| logs.get(bot).is_some_and(|log| log.messages.iter().any(|m| m.message_id == delivery));
            for room in rooms {
                note(format!("the transcript of the room {room}"), self.rooms.compact(&room, now, policy, force, &kept));
                note(format!("the timeline of the room {room}"), self.timeline.compact(&room_conv(&room), now, policy, force));
            }
        }
        (done, failed)
    }

    /// Before an id is used again: drops what a deletion that failed halfway left of it.
    pub fn finish_deletion(&mut self, bot: &str, now: u64) -> io::Result<()> {
        // A log beside a live bot is that bot's own, whatever is in the trash.
        let live = registry::exists(&self.home, bot)?;
        if !live && registry::trashed(&self.home)?.iter().any(|id| id == bot) {
            self.remove_bot(bot, now)?;
            // Only the log could reach the new bot. Opening the store tries the rest again.
            let _ = registry::empty_trash(&self.home, bot);
        }
        Ok(())
    }

    /// Turns since the bot was last asked to reflect; none while it still is to be.
    pub fn turns(&self, bot: &str) -> u32 {
        let Some(log) = self.logs.get(bot) else { return 0 };
        let open = |m: &Message| matches!(m.state, State::Queued | State::Delivering);
        if log.messages.iter().any(|m| m.kind == Kind::Reflection && open(m)) {
            return 0;
        }
        log.turns.delivered.max(log.turns.replied)
    }

    pub fn last_said(&self, bot: &str) -> Option<&Said> {
        self.logs.get(bot)?.last.as_ref()
    }

    /// How many messages the bot's transcript has, to it and from it.
    pub fn message_count(&self, bot: &str) -> usize {
        self.logs.get(bot).map_or(0, |log| log.messages.len() + log.sent.len() + log.replies.len())
    }

    /// Takes back what a room has queued for a bot, and returns that. What is
    /// being typed now cannot be, but is not queued again if it fails.
    pub fn cancel_room(&mut self, bot: &str, room: &str, why: &str, now: u64) -> io::Result<Vec<String>> {
        let prefix = delivery_prefix(room);
        let from_room = |m: &&Message| {
            m.kind == Kind::Room
                && m.client_id.as_ref().is_some_and(|key| key.starts_with(&prefix))
        };
        let ids = |state: State, messages: &[Message]| -> Vec<String> {
            let found = messages.iter().filter(from_room).filter(|m| m.state == state);
            found.filter(|m| m.revoked.is_none()).map(|m| m.message_id.clone()).collect()
        };
        let waiting = ids(State::Queued, self.messages(bot));
        for id in ids(State::Delivering, self.messages(bot)) {
            self.change(bot, &id, Event::Revoked, now, |m| m.revoked = Some(why.to_owned()))?;
        }
        for id in &waiting {
            self.change(bot, id, Event::Cancelled, now, |m| {
                m.state = State::Cancelled;
                m.next_attempt_ms = None;
                m.last_error = Some(why.to_owned());
            })?;
        }
        Ok(waiting)
    }

    pub fn remove_bot(&mut self, bot: &str, now: u64) -> io::Result<()> {
        self.rooms.forget_bot(bot, now)?;
        self.changes.forget_bot(bot)?;
        self.tasks.forget_bot(bot)?;
        self.routines.forget_bot(bot)?;
        self.channels.forget(&Reader::Bot(bot.to_owned()), now)?;
        self.drafts.forget_bot(bot)?;
        self.work.forget_bot(bot, now)?;
        self.timeline.remove(&bot_conv(bot))?;
        // What it was still to be told of edits and reactions (see `since`).
        let _ = fs::remove_file(crate::since::path(&self.home, bot));
        // Its own notes. What it told all bots stays (see `memory`).
        crate::memory::forget_bot(&self.home, bot)?;
        self.logs.remove(bot);
        match fs::remove_file(self.path(bot)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

impl Log {
    /// Takes up what the marker of a compaction carries of the lines that went.
    fn carry(&mut self, marker: Marker) {
        let carried = marker.compacted;
        self.next_seq = self.next_seq.max(marker.seq + 1);
        self.turns = Turns { delivered: carried.delivered, replied: carried.replied, reflecting: carried.reflecting };
        self.turn_over = carried.turn_over;
        self.asked = carried.asked.clone();
        self.last = carried.last.as_ref().map(|last| Said { from: last.from.clone(), kind: last.kind, text: last.text.clone(), failed: last.failed, at: last.at.clone() });
        self.sent.extend(carried.sent.iter().cloned());
        self.replies.extend(carried.replies.iter().cloned());
        self.told.extend(carried.told.iter().cloned());
        self.gone = carried.keys.clone();
        self.carried = Some(carried);
    }

    /// What the bot has read, and what is being typed in: its turn may begin
    /// before core says that all of it is there.
    fn typed(&self) -> impl Iterator<Item = &Message> {
        self.messages.iter().filter(|m| matches!(m.state, State::Delivering | State::Delivered))
    }

    fn apply(&mut self, bot: &str, entry: HistoryEntry) {
        self.next_seq = entry.seq + 1;
        let mut message = entry.message;
        let reflecting = self.turns.reflecting;
        self.turns.count(entry.event, message.kind);
        // The rest is between the daemon and the bot, not something somebody said.
        let said = match entry.event {
            Event::Queued => matches!(
                message.kind,
                Kind::Message | Kind::Dm | Kind::Question | Kind::Choice
            ),
            Event::Replied => {
                // What a bot said in a room is said there, not in its own chat.
                !(reflecting && message.kind == Kind::Reply
                    || message.room.is_some()
                    || message.kind == Kind::Notice
                    || says_nothing(&message.text))
            }
            event => event == Event::Sent,
        };
        if said && !message.deleted {
            self.last = Some(Said {
                from: message.from.clone(),
                kind: message.kind,
                text: match message.text.trim().is_empty() {
                    // Files only: their names stand for it.
                    true => preview(&message.attachments.iter().map(|file| file.name.as_str()).collect::<Vec<_>>().join(", ")),
                    false => preview(&message.text),
                },
                failed: message.state == State::Failed,
                at: entry.at.clone(),
            });
        }
        match entry.event {
            Event::Queued if message.kind == Kind::Answer => self.told.extend(message.client_id.clone()),
            Event::Queued if message.kind == Kind::Choice => self.open.retain(|(asked, _)| Some(&asked.message_id) != message.client_id.as_ref()),
            // In their own words, or they went on with something else.
            Event::Queued if message.kind == Kind::Message => self.open.clear(),
            Event::Replied if message.kind == Kind::Choice => self.open.push((message.clone(), false)),
            Event::Delivering => self.turn_over = true,
            // Unless the answer was quicker.
            Event::Delivered => self.asked = (marked(message.kind) && !self.answers.contains_key(&message.message_id)).then(|| message.message_id.clone()),
            Event::Replied if message.kind == Kind::Reply => {
                let (how, id) = message.client_id.as_deref().and_then(|key| key.split_once(':')).unzip();
                let asked = match id {
                    None => self.asked.take(),
                    Some(id) => {
                        self.asked.take_if(|asked| id.is_empty() || asked == id);
                        let known = self.messages.iter().rev().any(|m| m.message_id == id && marked(m.kind));
                        known.then(|| id.to_owned())
                    }
                };
                if let Some(asked) = asked {
                    let answer = Answer {
                        text: message.text.clone(),
                        sure: how == Some("answers"),
                        failed: message.state == State::Failed,
                        screen: message.screen,
                    };
                    self.answers.insert(asked, answer);
                }
            }
            _ => {}
        }
        let said = match entry.event {
            Event::Sent => Some(&mut self.sent),
            Event::Replied => Some(&mut self.replies),
            _ => None,
        };
        if let Some(said) = said {
            said.insert(message.message_id);
            return;
        }
        debug_assert_eq!(message.bot, bot);
        let known = self
            .messages
            .iter_mut()
            .rfind(|m| m.message_id == message.message_id);
        match known {
            Some(known) => {
                // The last thing said, if it was this: as it reads now, or no longer.
                let is_last = |last: &Said| last.at == known.created_at && last.from == known.from && last.kind == known.kind;
                match entry.event {
                    Event::Deleted => drop(self.last.take_if(|last| is_last(last))),
                    Event::Edited if !message.text.trim().is_empty() => {
                        if let Some(last) = self.last.as_mut().filter(|last| is_last(last)) {
                            last.text = preview(&message.text);
                        }
                    }
                    _ => {}
                }
                // An edit's line has the text as it is now, also when that is none.
                if message.text.is_empty() && !matches!(entry.event, Event::Edited | Event::Deleted) {
                    message.text = std::mem::take(&mut known.text);
                }
                if known.deleted {
                    // What the person took back stays gone, whatever a later line says.
                    message.deleted = true;
                    message.text = String::new();
                    message.choice = None;
                    message.attachments = Vec::new();
                } else if entry.event != Event::Deleted {
                    if message.choice.is_none() {
                        message.choice = known.choice.take();
                    }
                    if message.attachments.is_empty() {
                        message.attachments = std::mem::take(&mut known.attachments);
                    }
                }
                *known = message;
            }
            None => self.messages.push(message),
        }
    }
}

/// The start of a text on one line, without the marks of Markdown.
pub fn preview(text: &str) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        let word = word.trim_start_matches('#').replace("**", "").replace('`', "");
        if word.is_empty() {
            continue;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
        if let Some((end, _)) = line.char_indices().nth(PREVIEW_CHARS) {
            line.truncate(end);
            line.push('…');
            break;
        }
    }
    line
}

/// Kinds whose answers matter to the daemon.
fn marked(kind: Kind) -> bool {
    matches!(kind, Kind::Routine | Kind::Channel | Kind::Question)
}

const MARK: &str = "[nightherd message ";
/// What it was before the name changed. A terminal that was typed one, or a
/// log from then, still has it.
const OLD_MARK: &str = "[herdr message ";

/// What goes to the end of such a message when it is typed in, so that the
/// harness can say which message began a turn. Empty for others.
pub fn mark(message: &Message) -> String {
    if marked(message.kind) { format!("\n\n{MARK}{}]", message.message_id) } else { String::new() }
}

/// The message that a prompt is, by its mark.
pub fn marked_message(prompt: &str) -> Option<String> {
    // The last of either kind: the daemon's own stands at the end.
    let at = [MARK, OLD_MARK].into_iter().filter_map(|mark| prompt.rfind(mark).map(|at| at + mark.len())).max()?;
    let (id, rest) = prompt[at..].split_once(']')?;
    // claude puts a longer paste into a tag of its own: `</pasted_content id="1a2b">` comes last then,
    // and what the person had typed before it stands outside.
    let rest = rest.trim();
    let tag = rest.strip_prefix("</pasted_content").and_then(|rest| rest.strip_suffix('>'));
    let alone = prompt.trim_start().starts_with("<pasted_content") && prompt.matches("<pasted_content").count() == 1;
    let ends = rest.is_empty() || alone && tag.is_some_and(|inside| !inside.contains(['<', '>']));
    (ends && validate_message_id(id).is_ok()).then(|| id.to_owned())
}

fn no_message(bot: &str, message_id: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no message {message_id:?} for {bot:?}"))
}

pub fn validate_text(text: &str) -> io::Result<()> {
    validate_length(text, MAX_TEXT_BYTES)
}

/// A text that files come with: it may be empty then.
pub fn validate_attached(text: &str, files: usize, max: usize) -> io::Result<()> {
    if files > MAX_ATTACHMENTS {
        let problem = format!("a message can have at most {MAX_ATTACHMENTS} files");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, problem));
    }
    if files > 0 && text.trim().is_empty() {
        return Ok(());
    }
    validate_length(text, max)
}

fn validate_length(text: &str, max: usize) -> io::Result<()> {
    let problem = if text.trim().is_empty() {
        "a message needs text".to_owned()
    } else if text.len() > max {
        format!("a message can have at most {max} bytes")
    } else if text.contains('\0') {
        "a message cannot contain NUL".to_owned()
    } else {
        return Ok(());
    };
    Err(io::Error::new(io::ErrorKind::InvalidInput, problem))
}

/// An id a caller gives a message.
pub fn validate_message_id(id: &str) -> io::Result<()> {
    validate_key(id, MAX_KEY_BYTES)
}

fn validate_key(key: &str, max: usize) -> io::Result<()> {
    if key.is_empty() || key.len() > max || key.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a message id has 1-{max} printable bytes"),
        ));
    }
    Ok(())
}

pub fn new_message_id(now: u64) -> String {
    new_id('m', now)
}

/// Sorts by time and doesn't repeat across processes.
pub fn new_id(kind: char, now: u64) -> String {
    // Each RandomState is keyed differently: std's only source of randomness.
    let random = std::hash::RandomState::new().build_hasher().finish();
    format!("{kind}-{now:011x}-{random:016x}")
}

/// Tells the events of this run of the daemon from those of any other.
fn run_id(now: u64) -> String {
    let random = std::hash::RandomState::new().build_hasher().finish();
    format!("{now:x}{random:016x}")
}

/// Transcripts are private to the account.
pub fn create_private_dir(dir: &std::path::Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    fn home() -> (tempfile::TempDir, BotHome) {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        (tmp, home)
    }

    fn open(home: &BotHome) -> Store {
        Store::try_open(home, 0).unwrap().unwrap()
    }

    fn message(text: &str, client_id: Option<&str>) -> NewMessage {
        NewMessage {
            bot: "a".into(),
            kind: Kind::Message,
            from: "user".into(),
            text: text.into(),
            message_id: None,
            client_id: client_id.map(Into::into),
            trail: None,
            origin: None,
            hand_off: false,
        }
    }

    #[test]
    fn messages_and_history_survive_reopening() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let (first, _) = store.enqueue(message("one\ntwo", None), 5).unwrap();
        store.enqueue(message("three", None), 6).unwrap();
        let id = &first.message_id;
        store
            .change("a", id, Event::Delivering, 7, |m| m.state = State::Delivering)
            .unwrap();
        let done = store
            .change("a", id, Event::Delivered, 8, |m| m.state = State::Delivered)
            .unwrap();
        drop(store);

        let store = open(&home);
        assert_eq!(store.get("a", id), Some(&done));
        assert_eq!(done.text, "one\ntwo");
        assert_eq!(store.head("a").unwrap().text, "three");
        let history = store.history("a", 10, None).unwrap();
        let events: Vec<_> = history.iter().map(|e| (e.seq, e.event)).collect();
        assert_eq!(
            events,
            [
                (1, Event::Queued),
                (2, Event::Queued),
                (3, Event::Delivering),
                (4, Event::Delivered)
            ]
        );
        let page = store.history("a", 2, Some(4)).unwrap();
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn the_same_key_returns_the_first_record_even_after_reopening() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let (first, duplicate) = store.enqueue(message("hi", Some("k1")), 1).unwrap();
        assert!(!duplicate);
        drop(store);
        let mut store = open(&home);
        let (again, duplicate) = store.enqueue(message("changed", Some("k1")), 2).unwrap();
        assert!(duplicate);
        assert_eq!(again, first);
        let by_id = NewMessage {
            message_id: Some(first.message_id.clone()),
            ..message("other", None)
        };
        assert!(store.enqueue(by_id, 3).unwrap().1);
        // The key belongs to its sender.
        let dm = NewMessage {
            kind: Kind::Dm,
            from: "b".into(),
            ..message("hi", Some("k1"))
        };
        assert!(!store.enqueue(dm, 4).unwrap().1);
        assert_eq!(store.messages("a").len(), 2);
    }

    #[test]
    fn a_torn_last_line_is_dropped_and_a_bad_line_is_skipped() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        store.enqueue(message("one", None), 1).unwrap();
        let path = store.path("a");
        drop(store);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"garbage\n{\"seq\":9,\"at\"").unwrap();
        drop(file);

        let mut store = open(&home);
        store.enqueue(message("two", None), 2).unwrap();
        drop(store);
        let store = open(&home);
        let texts: Vec<_> = store.messages("a").iter().map(|m| &m.text).collect();
        assert_eq!(texts, ["one", "two"]);
    }

    #[test]
    fn interrupted_deliveries_are_queued_again() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let (m, _) = store.enqueue(message("hi", None), 1).unwrap();
        store
            .change("a", &m.message_id, Event::Delivering, 2, |m| {
                m.state = State::Delivering;
                m.attempts = 1;
            })
            .unwrap();
        drop(store);
        let store = open(&home);
        let m = store.head("a").unwrap();
        assert_eq!((m.state, m.attempts), (State::Queued, 1));
        let last = store.history("a", 1, None).unwrap().remove(0);
        assert_eq!(last.event, Event::Recovered);
    }

    #[test]
    fn a_delivery_to_a_session_is_not_tried_again_blindly() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let (m, _) = store.enqueue(message("hi", None), 1).unwrap();
        store
            .change("a", &m.message_id, Event::Delivering, 2, |m| {
                m.state = State::Delivering;
                m.session = true;
            })
            .unwrap();
        drop(store);
        let store = open(&home);
        assert!(store.head("a").is_none());
        let m = store.get("a", &m.message_id).unwrap();
        assert_eq!(
            (m.state, m.last_error.as_deref()),
            (State::Failed, Some(UNCERTAIN))
        );
        assert_eq!(
            store.history("a", 1, None).unwrap()[0].event,
            Event::Uncertain
        );
    }

    #[test]
    fn a_new_session_is_told_what_was_said_lately() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let said = |store: &mut Store, text: &str, now: u64| {
            let (m, _) = store.enqueue(message(text, None), now).unwrap();
            store
                .change("a", &m.message_id, Event::Delivered, now, |m| {
                    m.state = State::Delivered
                })
                .unwrap();
            m.message_id
        };
        said(&mut store, "one", 1);
        store
            .reply(
                "a",
                NewReply {
                    text: "two".into(),
                    ..NewReply::default()
                },
                2,
            )
            .unwrap();
        store
            .reply(
                "a",
                NewReply {
                    text: "broke".into(),
                    failed: true,
                    ..NewReply::default()
                },
                3,
            )
            .unwrap();
        store.notice("a", "n-1", "moved", 4).unwrap();
        assert!(!store.notice("a", "n-1", "moved", 4).unwrap());
        let now = said(&mut store, "three", 5);
        store.enqueue(message("waits", None), 6).unwrap();
        let recent = store.recent("a", &now).unwrap();
        assert_eq!(
            recent,
            [("person", "one".to_owned()), ("you", "two".to_owned())]
        );
        // A notice is nothing that the bot said.
        assert_eq!(store.last_said("a").unwrap().text, "waits");
        assert_eq!(store.next_of_person("a").unwrap().text, "waits");
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        assert!(store.enqueue(message(&long, None), 7).is_err());
        store
            .enqueue_within(message(&long, None), 7, MAX_SESSION_TEXT_BYTES)
            .unwrap();
        assert!(
            store
                .enqueue_within(
                    message(&"x".repeat(MAX_SESSION_TEXT_BYTES + 1), None),
                    7,
                    MAX_SESSION_TEXT_BYTES
                )
                .is_err()
        );
    }

    #[test]
    fn a_dm_is_in_both_transcripts_but_one_queue() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let dm = NewMessage {
            kind: Kind::Dm,
            from: "b".into(),
            ..message("psst", Some("k"))
        };
        store.enqueue(dm.clone(), 1).unwrap();
        store.enqueue(dm, 2).unwrap();
        let sent = store.history("b", 10, None).unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].event, sent[0].message.bot.as_str()), (Event::Sent, "a"));
        assert_eq!(store.pending_bots(), ["a"]);
    }

    #[test]
    fn only_one_owner_at_a_time() {
        let (_tmp, home) = home();
        let store = open(&home);
        assert!(Store::try_open(&home, 0).unwrap().is_none());
        drop(store);
        assert!(Store::try_open(&home, 0).unwrap().is_some());
    }

    #[test]
    fn opening_finishes_an_interrupted_deletion() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let config = crate::BotConfig::new("a", "A").unwrap();
        registry::create(&home, config.clone(), 1).unwrap();
        store.enqueue(message("hi", None), 1).unwrap();
        registry::move_to_trash(&home, "a").unwrap();
        drop(store); // the process died here
        let store = open(&home);
        assert!(store.messages("a").is_empty());
        assert!(!store.path("a").exists());
        assert!(registry::trashed(&home).unwrap().is_empty());
    }

    #[test]
    fn leftover_trash_does_not_touch_a_bot_created_since() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let config = crate::BotConfig::new("a", "A").unwrap();
        registry::create(&home, config.clone(), 1).unwrap();
        registry::move_to_trash(&home, "a").unwrap();
        registry::create(&home, config, 2).unwrap();
        store.enqueue(message("for the new one", None), 2).unwrap();
        drop(store);
        let store = open(&home);
        assert_eq!(store.head("a").unwrap().text, "for the new one");
        assert!(registry::exists(&home, "a").unwrap());
        assert!(registry::trashed(&home).unwrap().is_empty());
    }

    #[test]
    fn bad_messages_are_rejected() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        for text in ["", " \n", "a\0b", &"x".repeat(MAX_TEXT_BYTES + 1)] {
            assert!(store.enqueue(message(text, None), 1).is_err());
        }
        assert!(store.enqueue(message("ok", Some("")), 1).is_err());
        assert!(store.messages("a").is_empty());
    }
    const DAY: u64 = 24 * 60 * 60 * 1000;
    const THEN: u64 = 1_700_000_000_000;

    fn policy(keep_entries: usize) -> Policy {
        Policy { keep_entries, keep_ms: 30 * DAY, ..Policy::default() }
    }

    /// One message of the person that the bot read and answered, at `at`.
    fn turn(store: &mut Store, text: &str, key: &str, at: u64) -> String {
        let (m, _) = store.enqueue(message(text, Some(key)), at).unwrap();
        store.change("a", &m.message_id, Event::Delivering, at + 1, |m| m.state = State::Delivering).unwrap();
        store.change("a", &m.message_id, Event::Delivered, at + 2, |m| m.state = State::Delivered).unwrap();
        let reply = NewReply { id: Some(format!("r-{key}")), text: format!("answer to {text}"), ..Default::default() };
        store.reply("a", reply, at + 3).unwrap();
        m.message_id
    }

    #[test]
    fn a_compacted_log_keeps_what_is_new_and_means_what_it_meant() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        let old: Vec<String> = (0..20).map(|n| turn(&mut store, &format!("old {n}"), &format!("k{n}"), THEN + n * 1000)).collect();
        let now = THEN + 40 * DAY;
        let new: Vec<String> = (0..3).map(|n| turn(&mut store, &format!("new {n}"), &format!("n{n}"), now - DAY + n * 1000)).collect();
        let (turns, count) = (store.turns("a"), store.message_count("a"));
        let path = store.path("a");
        let before = fs::metadata(&path).unwrap().len();
        // Not long enough to be compacted by itself.
        assert_eq!(store.compact_log("a", now, &policy(2), false).unwrap(), None);
        let trimmed = store.compact_log("a", now, &policy(2), true).unwrap().unwrap();
        assert_eq!((trimmed.log, trimmed.id.as_str(), trimmed.trimmed), ("messages", "a", 20));
        assert_eq!(trimmed.bytes_before, before);
        assert_eq!(trimmed.bytes_after, fs::metadata(&path).unwrap().len());
        assert!(trimmed.bytes_after < before / 2, "{trimmed:?}");
        // The file begins with the marker, and has the lines of the new messages as they were.
        let text = fs::read_to_string(&path).unwrap();
        let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["compacted"]["lines"], 80);
        assert_eq!(first["compacted"]["messages"], 20);
        assert_eq!(first["compacted"]["first_at"], time::rfc3339(THEN));
        assert_eq!(text.lines().count(), 1 + 12);
        assert!(!text.contains("old 3") && text.contains("new 0"));
        let check = |store: &Store| {
            let ids: Vec<_> = store.messages("a").iter().map(|m| m.message_id.clone()).collect();
            assert_eq!(ids, new);
            assert_eq!(store.turns("a"), turns);
            assert_eq!(store.message_count("a"), count - 20);
            assert_eq!(store.last_said("a").unwrap().text, "answer to new 2");
            assert!(store.replied("a", "r-k3") && store.replied("a", "r-n1"));
            assert!(store.get("a", &old[3]).is_none());
            assert_eq!(store.compacted("a").unwrap()["messages"], 20);
            assert_eq!(store.history("a", 100, None).unwrap().len(), 12);
        };
        check(&store);
        // The same message again, under its key or its id: a repeat, without its words, and nothing is queued.
        let again = |store: &mut Store| {
            let (known, duplicate) = store.enqueue(message("old 3", Some("k3")), now).unwrap();
            assert_eq!((known.message_id.as_str(), duplicate, known.text.as_str(), known.state), (old[3].as_str(), true, "", State::Delivered));
            let by_id = NewMessage { message_id: Some(old[5].clone()), ..message("x", None) };
            assert!(store.enqueue(by_id, now).unwrap().1);
            assert!(store.head("a").is_none());
            // An answer under an id from before is known too.
            let reply = NewReply { id: Some("r-k7".into()), text: "again".into(), ..Default::default() };
            assert!(!store.reply("a", reply, now).unwrap().1);
        };
        again(&mut store);
        // After a restart it reads the same, and goes on from the same number.
        drop(store);
        let mut store = open(&home);
        check(&store);
        again(&mut store);
        let (m, duplicate) = store.enqueue(message("after", None), now).unwrap();
        assert!(!duplicate);
        let last = store.history("a", 1, None).unwrap().remove(0);
        assert_eq!((last.seq, &last.message.message_id), (93, &m.message_id));
        // Once more, later: what the first marker carried is carried on.
        let later = now + 40 * DAY;
        turn(&mut store, "newest", "z", later - DAY);
        // The message that waits is older than the cut, and stays with everything after it.
        assert_eq!(store.compact_log("a", later, &policy(1), true).unwrap().unwrap().trimmed, 3);
        assert!(store.get("a", &m.message_id).is_some_and(|m| m.state == State::Queued));
        drop(store);
        let mut store = open(&home);
        assert_eq!(store.compacted("a").unwrap()["messages"], 23);
        assert!(store.enqueue(message("old 3", Some("k3")), later).unwrap().1);
        assert!(store.enqueue(message("new 1", Some("n1")), later).unwrap().1);
        assert!(store.replied("a", "r-k3") && store.replied("a", "r-n2"));
        assert_eq!(store.head("a").unwrap().text, "after");
    }

    #[test]
    fn what_still_waits_is_never_compacted_away() {
        let (_tmp, home) = home();
        let mut store = open(&home);
        // The oldest message of all was never delivered.
        let (waiting, _) = store.enqueue(message("still waiting", Some("w")), THEN).unwrap();
        for n in 0..10 {
            let (m, _) = store.enqueue(message(&format!("old {n}"), None), THEN + 1000 + n).unwrap();
            store.change("a", &m.message_id, Event::Cancelled, THEN + 2000 + n, |m| m.state = State::Cancelled).unwrap();
        }
        let now = THEN + 90 * DAY;
        assert_eq!(store.compact_log("a", now, &policy(0), true).unwrap(), None);
        assert_eq!(store.head("a").unwrap().message_id, waiting.message_id);
        assert_eq!(store.messages("a").len(), 11);
        // An open question to the person stays with its line, however old.
        drop(store);
        let (_other, home) = self::home();
        let mut store = {
            let mut store = open(&home);
            turn(&mut store, "first", "f", THEN);
            // The last message the bot read is what its turn is taken to be of: it stays as well.
            turn(&mut store, "second", "s", THEN + 1000);
            let choice = Choice { options: vec![Offer { label: "Yes".into(), description: String::new() }], ..Default::default() };
            let (asked, _) = store.ask_for("a", None, None, "Go on?", choice, THEN + 5000).unwrap();
            assert_eq!(store.compact_log("a", now, &policy(0), true).unwrap().unwrap().trimmed, 1);
            assert_eq!(store.open("a").map(|m| m.message_id.clone()).collect::<Vec<_>>(), std::slice::from_ref(&asked));
            drop(store);
            let store = open(&home);
            assert_eq!(store.open("a").map(|m| m.message_id.clone()).collect::<Vec<_>>(), [asked]);
            store
        };
        // Everything new enough stays, whatever the count says. The old turn before it is no longer the last one.
        turn(&mut store, "recent", "r", now - DAY);
        assert_eq!(store.compact_log("a", now, &policy(0), true).unwrap().unwrap().trimmed, 1);
        assert_eq!(store.messages("a").iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["recent"]);
        assert_eq!(store.compact_log("a", now, &policy(0), true).unwrap(), None);
    }

}
