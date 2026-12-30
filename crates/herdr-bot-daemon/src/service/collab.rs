//! Bots that work together: a whole job handed from one bot to another,
//! what a bot says in a room, a question that a bot asks the person while it
//! works for another one, and a bot that addresses the person with `@user`.
//!
//! **Handing over.** `hand_off` is a question between bots (see `assistant`)
//! that says so. The bot that takes it does the job in its own chat. What it
//! says last is the result, and that is shown to the person in the
//! conversation the work began in (`origin_conv`), as part of the same work
//! tree. The bot that handed the job over is not given the result: it is on
//! record in its log, and it is told in a line at its next turn.
//!
//! **Rooms.** What a bot says last in a turn that a room's message began is
//! posted to the room by itself, with the hop and the turn of that message,
//! so the room's limits hold. A bot with nothing to add calls `skip_reply`.
//! Either way the answer is not shown in the bot's own chat once more.
//!
//! **Questions.** A bot that asks the person something while it works for
//! another bot asks in its own name: the question is its own, and the answer
//! goes to it. The person also sees it in the conversation the work began
//! in. Only the person answers it: no bot can.
//!
//! **`@user`.** A bot that addresses the person, in a room or in its answer,
//! is a notice for the person, and a mark on the room's message.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::routines::plain;
use super::subagents::{MAX_REPORT_BYTES, clip};
use super::{Params, Reply, Service, ServiceError, USER};
use crate::files::write_atomic;
use crate::mentions;
use crate::paths::BotHome;
use crate::prompt::template::{fill, part};
use crate::registry;
use crate::rooms::NewRoomMessage;
use crate::since;
use crate::store::{
    Event, Kind, MAX_TEXT_BYTES, Message, NewMessage, NewReply, State, Store, Trail, Turn,
    new_message_id, preview,
};
use crate::timeline::{Kind as EntryKind, NewEntry, bot_conv, message_entry, room_conv};
use crate::work;

/// Before the number of a mention, where notices are told apart. No other id has it.
pub(super) const MENTION: &str = "mention:";
/// So many mentions wait for the person at most: the oldest go first.
const MAX_MENTIONS: usize = 50;
/// What is left of a room's message for the frame around it.
const ROOM_FRAME_BYTES: usize = 4_096;

/// Under `.state/`: who said it has nothing to add to a room, what the
/// person was not told of yet, and which bots are still to hear that a job
/// they handed over is done. All of it outlasts the daemon, so that a restart
/// neither posts an answer that was skipped nor loses a notice.
const KEPT: &str = "collab.json";

/// A bot addressed the person.
#[derive(Clone, Serialize, Deserialize)]
struct Mention {
    id: u64,
    bot: String,
    /// The room it was said in, or none for the bot's own chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    room: Option<String>,
    text: String,
    /// The entry of the conversation that has it, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<String>,
}

/// A job that was handed over came to its end, and the bot that handed it
/// over is to hear of it with its next turn.
#[derive(Clone, Serialize, Deserialize)]
struct Handed {
    /// The bot that handed it over.
    bot: String,
    /// The entry of its chat that has the result.
    entry: String,
    /// When the result was recorded.
    at: String,
}

/// What is kept in [`KEPT`].
#[derive(Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    skips: HashMap<String, String>,
    #[serde(default)]
    mentions: Vec<Mention>,
    #[serde(default)]
    next_mention: u64,
    /// Not in a file of an earlier version, which had none to keep.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notes: Vec<Handed>,
}

#[derive(Default)]
pub(super) struct Collab {
    /// Where all of this is kept; none keeps it in memory only.
    path: Option<PathBuf>,
    /// Bots that said they have nothing to add to a room, each with the
    /// message that began the turn in which it said so.
    skips: Mutex<HashMap<String, String>>,
    /// What the person was not told of yet.
    mentions: Mutex<Vec<Mention>>,
    next_mention: AtomicU64,
    /// Results of jobs that were handed over, for the next turn of the bot
    /// that handed them over. Kept here, and in the file, until the store is
    /// free and they are among that bot's own notes (see
    /// `Service::handed_notes`).
    notes: Mutex<Vec<Handed>>,
    /// Questions that also show where the work began, while they are open:
    /// the bot that asked, and that conversation.
    relayed: Mutex<HashMap<String, (String, String)>>,
    /// Held while the file is written, so that it is written one at a time.
    keeping: Mutex<()>,
}

impl Collab {
    /// With what was kept before the daemon stopped. A file that cannot be
    /// read is begun anew: nothing but notices and skips is in it.
    pub(super) fn load(home: &BotHome) -> Self {
        let path = home.state_dir().join(KEPT);
        let kept = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Kept>(&bytes).unwrap_or_else(|e| {
                eprintln!(
                    "nightherd-botd: {} cannot be read, and is begun anew: {e}",
                    path.display()
                );
                Kept::default()
            }),
            Err(_) => Kept::default(),
        };
        // A number that was given out is not given out again.
        let next = kept.mentions.iter().map(|mention| mention.id + 1).max();
        Self {
            path: Some(path),
            skips: Mutex::new(kept.skips),
            next_mention: AtomicU64::new(kept.next_mention.max(next.unwrap_or(0))),
            mentions: Mutex::new(kept.mentions),
            notes: Mutex::new(kept.notes),
            ..Self::default()
        }
    }

    /// Writes the skips, the mentions and the notes down as they are now.
    fn keep(&self) {
        let Some(path) = &self.path else { return };
        // One at a time, from the look to the file: a save that looked
        // earlier must not write after one that looked later.
        let _one = self.keeping.lock().unwrap();
        let kept = Kept {
            skips: self.skips.lock().unwrap().clone(),
            mentions: self.mentions.lock().unwrap().clone(),
            next_mention: self.next_mention.load(Ordering::Relaxed),
            notes: self.notes.lock().unwrap().clone(),
        };
        let written = serde_json::to_vec(&kept)
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_atomic(path, &bytes));
        if let Err(e) = written {
            eprintln!("nightherd-botd: cannot write {}: {e}", path.display());
        }
    }
}

/// The turn of a bot that a room's message began.
struct RoomTurn {
    room: String,
    /// The message of the room, its turn and its hop.
    message_id: String,
    turn_id: String,
    hop: u32,
    seq: u64,
    deleted: bool,
    /// Since when the bot has it.
    since: String,
}

impl Service {
    // Handing a job over

    /// Whether the bot may pass something on to another one now: a dm, a
    /// question or a whole job. Without an end, bots could keep each other
    /// busy forever.
    pub(super) fn may_pass(&self, store: &Store, from: &str) -> Result<(), ServiceError> {
        let most = crate::tasks::MAX_CHAIN;
        if store.trail(from).chain >= most {
            let error = format!(
                "{most} messages, questions and jobs in a row came from what other bots said; the person has to say how to go on"
            );
            return Err(ServiceError::new("refused", error));
        }
        Ok(())
    }

    /// Shows what came of a job that was handed over in the conversation the
    /// work began in, and puts it on record in the log of the bot that handed
    /// it over, which is not given it.
    pub(super) fn bring_result(
        &self,
        store: &mut Store,
        job: &Message,
        end: Result<String, String>,
    ) -> Result<(), ServiceError> {
        let (from, by) = (job.from.as_str(), job.bot.as_str());
        let Ok(sender) = registry::load(&self.home, from) else {
            return Ok(());
        };
        let newer = |created: &String| *created > job.created_at;
        if sender.created_at.as_ref().is_some_and(newer) {
            // Another bot with the id of the one that handed it over.
            return Ok(());
        }
        // Where the work began, if that conversation is still there.
        let own = bot_conv(from);
        let conv = job.origin_conv.clone().filter(|conv| {
            match (conv.strip_prefix("bot:"), conv.strip_prefix("room:")) {
                (Some(bot), _) => registry::exists(&self.home, bot).unwrap_or(false),
                (_, Some(room)) => store.rooms.get(room).is_ok(),
                _ => false,
            }
        });
        let conv = conv.unwrap_or_else(|| own.clone());
        let failed = end.is_err();
        let text = match end {
            Ok(result) => clip(result, MAX_REPORT_BYTES),
            Err(error) => fill(
                part("handoff", "failed"),
                &[("bot", by), ("from", from), ("error", &preview(&error))],
            ),
        };
        let asked = job.trail.unwrap_or_default();
        let origin = job.origin_conv.clone().zip(job.work_tree.clone());
        let new = NewMessage {
            bot: from.to_owned(),
            kind: Kind::Answer,
            from: by.to_owned(),
            text: text.clone(),
            message_id: None,
            client_id: Some(job.message_id.clone()),
            trail: Some(Trail {
                outside: asked.outside || store.outside(by),
                ..asked
            }),
            origin: origin.map(|(origin_conv, work_tree)| work::Origin {
                origin_conv,
                work_tree,
            }),
            hand_off: true,
        };
        // Whoever handed it over was stopped: nothing of it is shown any more.
        let handed_in = work::turn(by, &job.message_id);
        let silent = store.work.silenced(&handed_in, from);
        let now = self.now();
        let (result, duplicate) = store.enqueue(new, now)?;
        if result.state == State::Queued {
            let why = match silent {
                true => "the work that handed it over was stopped".to_owned(),
                false if conv == own => {
                    format!("shown to the person here; {from} is not given it")
                }
                false => format!("shown to the person in {conv}; {from} is not given it"),
            };
            store.change(from, &result.message_id, Event::Cancelled, now, |m| {
                m.state = State::Cancelled;
                m.next_attempt_ms = None;
                m.last_error = Some(why);
            })?;
        }
        if duplicate || silent {
            return Ok(());
        }
        // Elsewhere than in the chat of the bot that handed it over, whose log has it.
        if conv != own {
            let mut body = json!({
                "text": text, "source": "handoff", "from": by, "by": from, "hand_off": true,
                "job": preview(&job.text),
            });
            if failed {
                body["failed"] = json!(true);
            }
            if result.trail.is_some_and(|trail| trail.outside) {
                body["outside"] = json!(true);
            }
            let new = NewEntry {
                id: Some(format!("h-{}", job.message_id)),
                author: bot_conv(by),
                kind: EntryKind::Text,
                turn: None,
                reply_to: None,
                body,
            };
            self.chat_add_to(&conv, new);
        } else if failed {
            // Its card in that chat says that nothing came of it.
            let entry = message_entry(&result.message_id);
            self.chat_update(from, &entry, json!({ "failed": true }));
        }
        // The bot that handed it over learns of it with its next turn.
        let entry = message_entry(&result.message_id);
        let note = Handed {
            bot: from.to_owned(),
            entry,
            at: result.created_at.clone(),
        };
        self.collab.notes.lock().unwrap().push(note);
        // Written down: a daemon that stops before that turn still tells it.
        self.collab.keep();
        Ok(())
    }

    /// Keeps what bots are to be told of jobs they handed over. Never called
    /// with the store held.
    pub(super) fn handed_notes(&self) {
        let notes = self.collab.notes.lock().unwrap().clone();
        if notes.is_empty() {
            return;
        }
        for note in &notes {
            let conv = bot_conv(&note.bot);
            self.noted(&note.bot, since::What::HandedBack, &conv, &note.entry, &note.at);
        }
        // Gone from here only once each is among its bot's notes, which keep
        // one entry once: stopped in between, none is lost or told twice.
        let told = |known: &Handed| notes.iter().any(|note| note.entry == known.entry);
        self.collab.notes.lock().unwrap().retain(|known| !told(known));
        self.collab.keep();
    }

    // Rooms

    /// The message that began this turn of the bot and, if that was a room's
    /// message, where it stands in the room. `turn` is what the bot's harness
    /// said of the turn with its answer; where it names no message, the
    /// store knows which one was typed in last. None when something else was
    /// taken into the turn since: what the person typed is not the room's.
    fn room_turn(
        &self,
        store: &Store,
        bot: &str,
        turn: Option<&Turn>,
    ) -> Option<(String, RoomTurn)> {
        let began = match turn {
            Some(turn) if turn.mixed => return None,
            Some(Turn {
                message_id: Some(id),
                ..
            }) => id.clone(),
            _ => {
                if store.mixed_turn(bot).is_some() {
                    return None;
                }
                store.turn_origin(bot)?.0.message_id.clone()
            }
        };
        let delivery = store.get(bot, &began).filter(|m| m.kind == Kind::Room)?;
        let key = delivery.client_id.as_ref()?;
        let (room, message) = store.rooms.delivery_of(key, bot)?;
        let at = RoomTurn {
            room: room.id.clone(),
            message_id: message.message_id.clone(),
            turn_id: message.turn_id.clone(),
            hop: message.hop,
            seq: message.seq,
            deleted: message.deleted,
            since: delivery.updated_at.clone(),
        };
        room.has(bot).then_some((began, at))
    }

    /// Before the answer of a turn is recorded: if a room's message began the
    /// turn, what the bot said last is posted to the room, unless it said
    /// that it has nothing to add, spoke there itself, or was stopped.
    /// Returns the room, for an answer that its own chat need not show.
    /// `whole` is whether the turn came to its own end with words of the bot's.
    fn room_answer(
        &self,
        store: &mut Store,
        bot: &str,
        turn: Option<&Turn>,
        text: &str,
        whole: bool,
    ) -> Option<String> {
        let skipped = self.collab.skips.lock().unwrap().remove(bot);
        if skipped.is_some() {
            self.collab.keep();
        }
        let (began, at) = self.room_turn(store, bot, turn)?;
        let skipped = skipped.is_some_and(|turn| turn == began);
        // An error, or what a terminal showed, is for the person alone.
        if !whole {
            return None;
        }
        let said = text.trim();
        let stopped = store.work.stopped(&work::turn(bot, &began));
        // It answered with the command, as bots did before, or as one whose
        // harness does not report its answers still does.
        let spoke = store.rooms.messages(&at.room).is_ok_and(|messages| {
            let later = messages.iter().filter(|m| m.seq > at.seq && m.from == bot);
            later
                .filter(|m| m.turn_id == at.turn_id)
                .any(|m| m.created_at >= at.since)
        });
        if skipped || stopped || spoke || at.deleted || said.is_empty() {
            return Some(at.room);
        }
        let most = MAX_TEXT_BYTES - ROOM_FRAME_BYTES;
        let text = match said.len() > most {
            true => format!(
                "{}…\n\n(Cut: it was too long for a room.)",
                &said[..said.floor_char_boundary(most)]
            ),
            false => said.to_owned(),
        };
        let new = NewRoomMessage {
            message_id: new_message_id(self.now()),
            // The same answer, reported once more, is not said twice.
            client_id: Some(format!("auto:{began}")),
            from: bot.to_owned(),
            text,
            hop: at.hop.saturating_add(1),
            turn_id: Some(at.turn_id.clone()),
            via: None,
            attachments: Vec::new(),
        };
        match self.post_at(store, &at.room, new, Some(&began)) {
            Ok(_) => Some(at.room),
            Err(e) => {
                // Not lost: it stays in the bot's own chat.
                eprintln!(
                    "nightherd-botd: cannot post what {bot} answered to the room {}: {}",
                    at.room, e.message
                );
                None
            }
        }
    }

    /// Records what a bot answered at the end of a turn, wherever that came
    /// from: a room's turn is answered in the room, a bot that addresses the
    /// person is a notice, and whoever waits for the answer is told.
    /// `whole`: the turn came to its own end, and the words are the bot's own.
    pub(super) fn answered(
        &self,
        store: &mut Store,
        bot: &str,
        mut new: NewReply,
        whole: bool,
    ) -> std::io::Result<(String, bool)> {
        let whole = whole && !new.failed && !new.screen && !new.by_routine;
        let known = new.id.as_ref().is_some_and(|id| store.replied(bot, id));
        if !known {
            new.room = self.room_answer(store, bot, new.turn.as_ref(), &new.text, whole);
        }
        let (in_room, text) = (new.room.is_some(), new.text.clone());
        let (id, fresh) = store.reply(bot, new, self.now())?;
        // In a room the room's message says it.
        if fresh && whole && !in_room && addresses_person(&text) {
            self.mentioned(bot, None, &text, None);
        }
        self.bring_answers(store);
        Ok((id, fresh))
    }

    /// `skip_reply`: the bot has nothing to add to the room whose message
    /// began its turn. What it says last in that turn is not posted.
    pub(super) fn room_skip(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        // What its session is at; in a terminal, what the store knows of its turn.
        let turn = self.active_turn(&bot).map(|id| Turn {
            message_id: Some(id),
            mixed: false,
        });
        let store = self.store();
        let Some((began, at)) = self.room_turn(&store, &bot, turn.as_ref()) else {
            let why = "this turn is not an answer to a room's message; there is nothing to skip";
            return Err(ServiceError::new("invalid", why));
        };
        drop(store);
        self.collab.skips.lock().unwrap().insert(bot.clone(), began);
        self.collab.keep();
        Ok(json!({ "bot": bot, "room": at.room, "message": at.message_id, "skipped": true }))
    }

    // `@user`

    /// A bot addressed the person: they are told, by a window or the system.
    pub(super) fn mentioned(
        &self,
        bot: &str,
        room: Option<&str>,
        text: &str,
        entry: Option<String>,
    ) {
        let conv = room.map_or_else(|| bot_conv(bot), room_conv);
        let mention = Mention {
            id: self.collab.next_mention.fetch_add(1, Ordering::Relaxed),
            bot: bot.to_owned(),
            room: room.map(str::to_owned),
            text: preview(text),
            entry: entry.clone(),
        };
        {
            let mut mentions = self.collab.mentions.lock().unwrap();
            mentions.push(mention);
            let over = mentions.len().saturating_sub(MAX_MENTIONS);
            mentions.drain(..over);
        }
        self.collab.keep();
        // Whoever follows the conversation knows at once.
        let fields = json!({ "bot": bot, "entry": entry });
        self.events.emit(&conv, "mention", &self.at(), fields);
    }

    /// Mentions that the person was not told of yet, each with its id for
    /// [`Self::mention_told`].
    pub(super) fn mention_notices(&self, store: &Store) -> Vec<(String, Value)> {
        let mentions = self.collab.mentions.lock().unwrap();
        let mut notices = Vec::new();
        for mention in mentions.iter() {
            let Ok(bot) = registry::load(&self.home, &mention.bot) else {
                continue;
            };
            let mut notice = json!({
                "kind": "mention", "bot": bot.id, "name": bot.name, "text": plain(&mention.text),
            });
            if let Some(room) = &mention.room {
                notice["room"] = json!(room);
                let name = store.rooms.get(room).map(|room| room.name.clone());
                notice["room_name"] = json!(name.unwrap_or_else(|_| room.clone()));
            }
            if let Some(entry) = &mention.entry {
                notice["entry"] = json!(entry);
            }
            notices.push((format!("{MENTION}{}", mention.id), notice));
        }
        notices
    }

    pub(super) fn mention_told(&self, id: &str) {
        let before = {
            let mut mentions = self.collab.mentions.lock().unwrap();
            let before = mentions.len();
            mentions.retain(|mention| mention.id.to_string() != id);
            before != mentions.len()
        };
        if before {
            self.collab.keep();
        }
    }

    // Questions of a bot that works for another one

    /// The conversation in which the work began that the bot is at, if that
    /// is the chat of another bot with the person: where a question of this
    /// bot to the person shows too. Never called with the store held.
    pub(super) fn works_for(&self, bot: &str) -> Option<String> {
        let active = self.active_turn(bot)?;
        let store = self.store();
        let began = store.get(bot, &active)?;
        // The person's answer to a question that showed there: still that work.
        if began.from == USER {
            return began.relayed_to.clone();
        }
        let handed = matches!(began.kind, Kind::Dm | Kind::Question);
        let conv = began.origin_conv.clone();
        let conv = conv.or_else(|| handed.then(|| bot_conv(&began.from)))?;
        let other = conv.strip_prefix("bot:").filter(|other| *other != bot)?;
        registry::exists(&self.home, other)
            .unwrap_or(false)
            .then_some(conv)
    }

    /// A question of `bot` is on record that also shows in `conv`, where the
    /// work began: its card there says who asks.
    pub(super) fn relay_shown(&self, bot: &str, conv: &str, asked: &Message) {
        let entry = message_entry(&asked.message_id);
        let known = self.timeline.get(conv, &entry);
        if !matches!(known, Ok(None)) {
            return;
        }
        let choice = asked.choice.clone().unwrap_or_default();
        let name = registry::load(&self.home, bot).map(|config| config.name);
        let mut body = json!({
            "question": asked.text, "options": choice.options, "several": choice.several, "state": "open",
            "asker": { "id": bot, "name": name.unwrap_or_else(|_| bot.to_owned()) },
        });
        if asked.trail.is_some_and(|trail| trail.outside) {
            body["outside"] = json!(true);
        }
        let new = NewEntry {
            id: Some(entry),
            author: bot_conv(bot),
            kind: EntryKind::Choice,
            turn: None,
            reply_to: None,
            body,
        };
        self.chat_add_to(conv, new);
        let waits = (bot.to_owned(), conv.to_owned());
        let mut relayed = self.collab.relayed.lock().unwrap();
        relayed.insert(asked.message_id.clone(), waits);
    }

    /// Brings the cards of questions that show where the work began up to
    /// date: one that the person answered, passed over, or closed by writing
    /// something else says so there too. Never called with the store held.
    pub(super) fn relayed_tend(&self) {
        let mut over = Vec::new();
        {
            let store = self.store();
            let mut relayed = self.collab.relayed.lock().unwrap();
            // After a start: those that were open before it.
            for asked in store.relayed_open() {
                if let Some(conv) = &asked.relayed_to {
                    let waits = (asked.from.clone(), conv.clone());
                    relayed.entry(asked.message_id.clone()).or_insert(waits);
                }
            }
            relayed.retain(|id, (bot, conv)| {
                if store.open(bot).any(|m| m.message_id == *id) {
                    return true;
                }
                let patch = match store.picked(bot, id) {
                    Some(answer) => {
                        let picked = answer.choice.as_ref().map(|choice| choice.picked.clone());
                        let picked = picked.unwrap_or_default();
                        let state = if picked.is_empty() { "skipped" } else { "answered" };
                        json!({ "state": state, "picked": picked, "answer": answer.text, "answer_id": answer.message_id })
                    }
                    None => json!({ "state": "closed" }),
                };
                over.push((conv.clone(), message_entry(id), patch));
                false
            });
        }
        for (conv, entry, patch) in over {
            if let Err(e) = self.timeline.update(&conv, &entry, patch, &self.at()) {
                eprintln!("nightherd-botd: cannot change the timeline of {conv}: {e}");
            }
        }
    }
}

/// Whether a text addresses the person with `@user`.
pub(super) fn addresses_person(text: &str) -> bool {
    mentions::parse(text)
        .iter()
        .any(|name| name == mentions::USER)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saves from several threads at once: the file ends as the memory is,
    /// and not as one of them saw it before another added its note.
    #[test]
    fn saves_at_the_same_time_leave_the_latest_in_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(KEPT);
        let collab = Collab {
            path: Some(path.clone()),
            ..Collab::default()
        };
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let collab = &collab;
                scope.spawn(move || {
                    for n in 0..10 {
                        let note = Handed {
                            bot: format!("bot-{thread}"),
                            entry: format!("entry-{thread}-{n}"),
                            at: String::new(),
                        };
                        collab.notes.lock().unwrap().push(note);
                        collab.keep();
                    }
                });
            }
        });
        let kept: Kept = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let entries = |notes: &[Handed]| {
            let mut entries: Vec<String> = notes.iter().map(|note| note.entry.clone()).collect();
            entries.sort();
            entries
        };
        assert_eq!(kept.notes.len(), 80);
        assert_eq!(
            entries(&kept.notes),
            entries(&collab.notes.lock().unwrap())
        );
    }
}
