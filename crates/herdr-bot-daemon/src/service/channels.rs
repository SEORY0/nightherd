//! Channels: who may write to a bot from outside, and what goes out.
//!
//! In: a message counts only from a person a link allows, in the channel it is
//! for. It is recorded and queued before the messenger is told that it arrived,
//! so one that comes twice is one. The bot reads it as something that was
//! written outside (`[inbound]`), in JSON, also when its writer is an owner
//! of the link: the turn it begins is asked about like one of a bot at `ask`
//! (see `store::Store::outside` and `sessions`), and what it wants to do
//! waits at a card in the person's own chat. Files that come with it are
//! kept as blobs. An edit, a delete or a reaction changes the message it is
//! about in the chat, and begins no turn.
//!
//! Out: the answer to such a message goes back to its thread by itself,
//! with the files and the card the bot showed in that turn, but only when
//! the harness said that this message began the turn (see `store::Turn`).
//! Everything else a bot wants to post waits for the person, as does an
//! answer that looks like it has a secret in it.
//!
//! After the daemon was off: each link remembers the last message it
//! handled, and what was written since is fetched where the messenger has a
//! way (`catch_up`). What is too old by then is not answered by itself: the
//! person is told how much there was.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::{Flushing, Params, Reply, Service, ServiceError, USER, to_json};
use super::rich::was_read;
use crate::audit;
use crate::blobs::{self, Attachment, MAX_ATTACHMENTS, MAX_BLOB_BYTES};
use crate::channels::secrets::Secrets;
use crate::channels::store::{Connection, DEFAULT_CATCH_UP_S, Link, NewOutgoing, OutState, Outgoing, Reader, Received, after, unlinked};
use crate::channels::{Adapter, ChannelError, Incoming, IncomingAttachment, MessageKind, Messenger, OutgoingAttachment, OutgoingMessage, Place, Sink, card_text};
use crate::core::{BOT_LABEL, TASK_LABEL};
use crate::guard::{self, Risk};
use crate::prompt::situation;
use crate::registry;
use crate::rooms::{NewRoomMessage, Via};
use crate::routines::{Routine, Run, RunState};
use crate::since;
use crate::store::{Kind, MAX_TEXT_BYTES, NewMessage, State, Store, new_message_id, validate_text};
use crate::time;
use crate::timeline::{Kind as EntryKind, bot_conv, message_entry, room_conv};
use crate::work;

const HOUR_MS: u64 = 3_600_000;
/// An answer that did not come by then is not waited for.
const OPEN_MS: u64 = 24 * HOUR_MS;
const DEFAULT_PER_HOUR: u32 = 30;
const MAX_ATTEMPTS: u32 = 8;
const RETRY_BASE_MS: u64 = 2_000;
const RETRY_MAX_MS: u64 = 5 * 60_000;
/// Slack takes about one message a second for a channel.
const PACE: Duration = Duration::from_millis(1_100);
/// Of who was not let in, for the person to find an id to allow.
const SEEN: usize = 10;
const DEFAULT_OUT: usize = 50;
const SCREEN: &str = "the bot handed in no answer, so this was taken from the screen of its terminal";
const UNSURE: &str = "something else was typed into the bot's terminal in between, or its program does not say what it answers";
/// Tokens that could not be read are looked at again after that.
const DIAL_AGAIN_MS: u64 = 30_000;
/// Of what was missed in one link, at most so many messages are fetched.
const CATCH_UP_LIMIT: usize = 200;
/// A link is asked again for what was missed, from where the last answer
/// ended, so many times in one look: an answer has the oldest first and
/// may not be all.
const CATCH_UP_ROUNDS: usize = 5;
/// Threads of a channel that are asked for by themselves in one look: the
/// ones something was last written in.
const KNOWN_THREADS: usize = 20;
/// A look for what was missed that did not go through is tried again after
/// that, and after twice as long each time since.
const CATCH_AGAIN_MS: u64 = 30_000;
/// Who wrote what was missed, by id, in the note about it.
const MISSED_NAMED: usize = 5;
/// An emoji as a messenger names it is short.
const MAX_REACTION_CHARS: usize = 64;

/// What the daemon has of a connection while it runs.
#[derive(Default)]
pub(super) struct Lines(Mutex<HashMap<String, Line>>);

struct Line {
    stop: Arc<AtomicBool>,
    adapter: Option<Arc<dyn Adapter>>,
    state: &'static str,
    error: Option<String>,
    since: String,
    dialed_ms: u64,
    /// What was missed was looked for since it is connected, and all of it was fetched.
    caught: bool,
    /// It is being looked for just now.
    catching: bool,
    /// A look that failed is not tried again before then.
    catch_again_ms: u64,
    catch_failures: u32,
    /// How often it came up: a look that began before the last time is not the last word.
    ups: u64,
}

/// Outlives the connection's lines, but not the daemon.
#[derive(Default)]
pub(super) struct Turned(Mutex<HashMap<String, VecDeque<Value>>>);

/// What the last look for missed messages found, by connection. Not kept
/// over a restart: the cursors are.
#[derive(Default)]
pub(super) struct Caught(Mutex<HashMap<String, Value>>);

/// Which links are not read up to now, by connection: what was missed
/// there is still to be fetched, or is being fetched. A message that comes
/// in meanwhile does not move such a link's cursor, or the cursor would
/// pass what was not fetched yet; how far it came is kept here until the
/// look for what was missed got to the end of the link.
///
/// The count of how often a connection came up is one for all of them,
/// and is not forgotten with a connection: a number is never given twice,
/// so a look that began before a connection was hung up cannot pass for
/// one that began after it came up again.
#[derive(Default)]
pub(super) struct Behind(Mutex<Held>);

#[derive(Default)]
struct Held {
    /// The last number given to a connection that came up.
    ups: u64,
    waiting: HashMap<String, Waiting>,
}

#[derive(Default)]
struct Waiting {
    /// The connection came up with a history to ask: each link waits for a look.
    late: bool,
    /// The number of the last time it came up (see `Held::ups`), 0 before the first. What came in
    /// before the last time says nothing of what was missed since.
    ups: u64,
    /// Links that a look read to their end since it last came up.
    caught: HashSet<String>,
    /// Links that are looked at just now, and by how many.
    looking: HashMap<String, usize>,
    /// By link: the newest message that came in while it was behind.
    live: HashMap<String, String>,
}

impl Behind {
    fn of<T>(&self, connection: &str, change: impl FnOnce(&mut Waiting) -> T) -> T {
        change(self.0.lock().unwrap().waiting.entry(connection.to_owned()).or_default())
    }

    /// The connection is there (again): its links are behind, where there is a history to ask.
    fn up(&self, connection: &str, history: bool) {
        let mut held = self.0.lock().unwrap();
        held.ups += 1;
        let ups = held.ups;
        let waiting = held.waiting.entry(connection.to_owned()).or_default();
        (waiting.late, waiting.ups) = (history, ups);
        waiting.caught.clear();
        waiting.live.clear();
    }

    fn ups(&self, connection: &str) -> u64 {
        self.of(connection, |waiting| waiting.ups)
    }

    /// A message came in at `place` of a link. Whether the link is behind:
    /// then the place is kept here, and the link's cursor stays.
    fn hold(&self, connection: &str, link: &str, place: &str) -> bool {
        self.of(connection, |waiting| {
            let behind = waiting.looking.contains_key(link) || (waiting.late && !waiting.caught.contains(link));
            if behind && waiting.live.get(link).is_none_or(|known| after(place, known)) {
                waiting.live.insert(link.to_owned(), place.to_owned());
            }
            behind
        })
    }

    /// A link that was never read has nothing behind it.
    fn began(&self, connection: &str, link: &str) {
        self.of(connection, |waiting| {
            waiting.caught.insert(link.to_owned());
            waiting.live.remove(link);
        });
    }

    /// A look at a link begins.
    fn look(&self, connection: &str, link: &str) {
        self.of(connection, |waiting| {
            *waiting.looking.entry(link.to_owned()).or_default() += 1;
            waiting.caught.remove(link);
        });
    }

    /// A look at a link is over. With `whole`, it read the link to its end,
    /// and the connection had come up that many times when it last asked:
    /// unless it came up again since, the link is not behind any more, and
    /// the newest that came in meanwhile is returned for its cursor.
    fn looked(&self, connection: &str, link: &str, whole: Option<u64>) -> Option<String> {
        self.of(connection, |waiting| {
            if let Some(looks) = waiting.looking.get_mut(link) {
                *looks -= 1;
                if *looks == 0 {
                    waiting.looking.remove(link);
                }
            }
            if whole != Some(waiting.ups) {
                return None;
            }
            waiting.caught.insert(link.to_owned());
            waiting.live.remove(link)
        })
    }

    fn forget(&self, connection: &str) {
        self.0.lock().unwrap().waiting.remove(connection);
    }
}

#[cfg(test)]
mod behind_tests {
    use super::Behind;

    #[test]
    fn a_look_from_before_a_connection_was_forgotten_does_not_catch_it_after_it_came_up_again() {
        let behind = Behind::default();
        behind.up("slack", true);
        // A look begins, and outlives the line.
        let stale = behind.ups("slack");
        behind.look("slack", "general");
        behind.forget("slack");
        // It is there again: something was written in the gap, and one more message comes in.
        behind.up("slack", true);
        assert!(behind.ups("slack") > stale, "a number is not given twice");
        assert!(behind.hold("slack", "general", "5"));
        // The old look read to the end of what it saw: that is not the end of the gap.
        assert_eq!(behind.looked("slack", "general", Some(stale)), None);
        assert!(behind.hold("slack", "general", "6"), "the link is still behind");
        // A look that began after it came up is the one that catches it.
        let fresh = behind.ups("slack");
        behind.look("slack", "general");
        assert_eq!(behind.looked("slack", "general", Some(fresh)), Some("6".to_owned()));
        assert!(!behind.hold("slack", "general", "7"));
    }

    #[test]
    fn the_numbers_only_go_up_over_all_connections() {
        let behind = Behind::default();
        let mut seen = Vec::new();
        for connection in ["a", "b", "a"] {
            behind.up(connection, false);
            seen.push(behind.ups(connection));
            behind.forget(connection);
            assert_eq!(behind.ups(connection), 0, "a forgotten one never came up");
            behind.forget(connection);
        }
        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "{seen:?}");
    }
}

/// The files of a message that were taken in, and a line for each that was not.
#[derive(Default)]
struct Files {
    attachments: Vec<Attachment>,
    notes: Vec<String>,
}

/// What became of a routine's report that is for a channel.
pub(super) enum Reported {
    /// It goes out.
    Queued,
    /// It waits for the person's word.
    Waits,
    /// It cannot go there, and why.
    Not(String),
}

pub type MakeAdapter = Box<dyn Fn(Messenger, Secrets) -> io::Result<Arc<dyn Adapter>> + Send + Sync>;

struct Taking<'a> {
    service: &'a Service,
    connection: &'a str,
}

impl Sink for Taking<'_> {
    fn up(&self) {
        self.service.note_line(self.connection, "connected", None);
        // Each time it is there again, what was written meanwhile is looked for (see `channels_all`).
        let mut lines = self.service.lines.0.lock().unwrap();
        let line = lines.get_mut(self.connection);
        // Until that look is through, what comes in does not move the cursors (see `Behind`).
        let history = line.as_ref().is_some_and(|line| line.adapter.as_ref().is_some_and(|adapter| adapter.capabilities().backfill));
        self.service.behind.up(self.connection, history);
        if let Some(line) = line {
            (line.caught, line.catch_again_ms, line.catch_failures) = (false, 0, 0);
            line.ups += 1;
        }
    }

    fn take(&self, message: Incoming) -> io::Result<()> {
        self.service.take(self.connection, message).map_err(|e| io::Error::other(e.message))
    }
}

impl Service {
    // The person's

    /// Of any messenger. The tokens are in the vault already (see `secrets`), and are read from nowhere else.
    /// Again for one that is there: with new tokens.
    pub(super) fn channel_connect(&self, params: Params) -> Reply {
        params.only(&["id", "messenger", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let messenger: Messenger = params.text("messenger")?.parse()?;
        let secrets = Secrets::load(&self.vault, &id, messenger)?;
        self.audited(audit::PERSON, None, "secret", format!("{} for the connection {id}", secrets.names(&id).join(", ")), "set");
        let mut store = self.store();
        let at = time::rfc3339(self.now());
        let new = Connection { id: id.clone(), messenger, enabled: true, links: Vec::new(), created_at: at, updated_at: String::new() };
        let mut connection = store.channels.connection(&id).cloned().unwrap_or(new);
        if connection.messenger != messenger {
            return Err(ServiceError::new("already_exists", format!("{id:?} is a connection to another messenger")));
        }
        connection.enabled = true;
        let connection = store.channels.save(connection, self.now())?;
        drop(store);
        self.hang_up(&id);
        Ok(json!({ "connection": self.connection_json(&connection)? }))
    }

    /// Forgets its links, messages and tokens.
    pub(super) fn channel_disconnect(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let messenger = {
            let mut store = self.store();
            let messenger = store.channels.connection(&id)?.messenger;
            store.channels.delete(&id)?;
            messenger
        };
        self.hang_up(&id);
        self.turned.0.lock().unwrap().remove(&id);
        // Its own tokens and nothing else: other secrets of the person's may have names that begin alike.
        let gone = Secrets::forget(&self.vault, &id, messenger)?;
        if !gone.is_empty() {
            self.audited(audit::PERSON, None, "secret", format!("{} of the connection {id}", gone.join(", ")), "deleted");
        }
        Ok(json!({ "deleted": id }))
    }

    pub(super) fn channel_link(&self, params: Params) -> Reply {
        params.only(&[
            "connection", "channel", "thread", "name", "bot", "room", "allow", "owners", "mention_only", "notices", "per_hour", "catch_up_s",
            "allow_attachments", "caller",
        ])?;
        self.person_only(&params)?;
        let reader = match (params.optional("bot")?, params.optional("room")?) {
            (Some(bot), None) => Reader::Bot(bot),
            (None, Some(room)) => Reader::Room(room),
            _ => return Err(ServiceError::new("invalid", "say which bot or which room reads it")),
        };
        let channel = params.text("channel")?;
        let allow: Vec<String> = params.optional("allow")?.unwrap_or_default();
        let owners = owners_among(&allow, params.optional("owners")?.unwrap_or_default(), &reader)?;
        let mut store = self.store();
        self.held(&store, &reader)?;
        let link = Link {
            name: params.optional("name")?.unwrap_or_else(|| channel.to_lowercase()),
            place: Place { channel, thread: params.optional("thread")? },
            reader,
            allow,
            owners,
            mention_only: params.flag("mention_only")?,
            notices: params.flag("notices")?,
            per_hour: params.optional("per_hour")?.unwrap_or(DEFAULT_PER_HOUR),
            cursor: None,
            catch_up_s: params.optional("catch_up_s")?.unwrap_or(DEFAULT_CATCH_UP_S),
            allow_attachments: params.optional("allow_attachments")?.unwrap_or(true),
            created_at: time::rfc3339(self.now()),
        };
        let mut connection = store.channels.connection(&params.text("connection")?)?.clone();
        connection.links.push(link.clone());
        store.channels.save(connection, self.now())?;
        Ok(json!({ "link": link }))
    }

    pub(super) fn channel_unlink(&self, params: Params) -> Reply {
        params.only(&["name", "caller"])?;
        self.person_only(&params)?;
        let link = self.store().channels.unlink(&params.text("name")?, self.now())?;
        Ok(json!({ "link": link }))
    }

    /// Who may write there from now on, in place of who could until now. With
    /// `owners`, who of them is the person; without, those who still may write stay it.
    pub(super) fn channel_allow(&self, params: Params) -> Reply {
        params.only(&["name", "allow", "owners", "caller"])?;
        self.person_only(&params)?;
        let name = params.text("name")?;
        let allow: Vec<String> = params.optional("allow")?.unwrap_or_default();
        let owners: Option<Vec<String>> = params.optional("owners")?;
        let mut store = self.store();
        let mut connection = store.channels.named(&name)?.0.clone();
        let mut changed = None;
        for link in connection.links.iter_mut().filter(|l| l.name == name) {
            link.owners = match &owners {
                Some(owners) => owners_among(&allow, owners.clone(), &link.reader)?,
                None => link.owners.iter().filter(|id| allow.contains(id)).cloned().collect(),
            };
            link.allow = allow.clone();
            changed = Some(link.clone());
        }
        store.channels.save(connection, self.now())?;
        Ok(json!({ "link": changed }))
    }

    /// Changes what a link was made with, and only what is named: who may
    /// write and who of them is the person, what is read, whether routines
    /// report there, how old a missed message may be, and whether files are
    /// taken. Where it is and who reads it stay: for those, unlink it.
    pub(super) fn channel_link_update(&self, params: Params) -> Reply {
        params.only(&["name", "allow", "owners", "mention_only", "notices", "per_hour", "catch_up_s", "allow_attachments", "caller"])?;
        self.person_only(&params)?;
        let name = params.text("name")?;
        let allow: Option<Vec<String>> = params.optional("allow")?;
        let owners: Option<Vec<String>> = params.optional("owners")?;
        let mut store = self.store();
        let mut link = store.channels.named(&name)?.1.clone();
        if let Some(allow) = allow {
            link.allow = allow;
        }
        let owners = owners.unwrap_or_else(|| link.owners.iter().filter(|id| link.allow.contains(id)).cloned().collect());
        link.owners = owners_among(&link.allow, owners, &link.reader)?;
        if let Some(mention_only) = params.optional("mention_only")? {
            link.mention_only = mention_only;
        }
        if let Some(notices) = params.optional("notices")? {
            link.notices = notices;
        }
        if let Some(per_hour) = params.optional("per_hour")? {
            link.per_hour = per_hour;
        }
        if let Some(catch_up_s) = params.optional("catch_up_s")? {
            link.catch_up_s = catch_up_s;
        }
        if let Some(allow_attachments) = params.optional("allow_attachments")? {
            link.allow_attachments = allow_attachments;
        }
        let link = store.channels.change_link(&name, self.now(), |known| *known = link)?;
        Ok(json!({ "link": link }))
    }

    /// Looks now for what was written while the daemon was off, on a
    /// connection that is up. With `inspect`, only what the last look found.
    pub(super) fn channel_catch_up(&self, params: Params) -> Reply {
        params.only(&["id", "inspect", "caller"])?;
        let id = params.text("id")?;
        let messenger = self.store().channels.connection(&id)?.messenger;
        if params.flag("inspect")? {
            let last = self.caught.0.lock().unwrap().get(&id).cloned();
            return Ok(json!({ "connection": id, "backfill": messenger.capabilities().backfill, "last": last }));
        }
        self.person_only(&params)?;
        let adapter = self.lines.0.lock().unwrap().get(&id).and_then(|line| line.adapter.clone());
        let Some(adapter) = adapter else {
            return Err(ServiceError::new("not_ready", format!("{id} is not connected, so nothing can be fetched; see channel list")));
        };
        let found = self.catch_up(&id, &*adapter)?;
        Ok(json!({ "connection": id, "backfill": adapter.capabilities().backfill, "last": found }))
    }

    /// Every connection as it is now, and what waits for the person.
    pub(super) fn channel_list(&self, params: Params) -> Reply {
        params.only(&[])?;
        let connections: Vec<_> = self.store().channels.connections().cloned().collect();
        let connections = connections.iter().map(|c| self.connection_json(c)).collect::<Result<Vec<_>, _>>()?;
        let store = self.store();
        let waiting: Vec<_> = store.channels.outgoing().filter(|o| for_the_person(o)).collect();
        Ok(json!({ "connections": connections, "waiting": waiting }))
    }

    /// What went out or wants to, newest first.
    pub(super) fn channel_outbox(&self, params: Params) -> Reply {
        params.only(&["bot", "link", "all", "limit"])?;
        let (bot, link) = (params.optional::<String>("bot")?, params.optional::<String>("link")?);
        let (all, limit) = (params.flag("all")?, params.optional("limit")?.unwrap_or(DEFAULT_OUT));
        let store = self.store();
        let messages = store.channels.outgoing().rev().filter(|o| {
            (all || !matches!(o.state, OutState::Sent | OutState::Rejected))
                && (bot.is_none() || o.bot == bot)
                && link.as_ref().is_none_or(|link| *link == o.link)
        });
        Ok(json!({ "messages": messages.take(limit).collect::<Vec<_>>() }))
    }

    /// Sends it, or sends again what failed. What it says cannot change any more.
    pub(super) fn channel_approve(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        self.approve_out(&params.text("id")?)
    }

    pub(super) fn channel_reject(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        self.reject_out(&params.text("id")?)
    }

    /// The person's word that it goes out, also as `draft.send`.
    pub(super) fn approve_out(&self, id: &str) -> Reply {
        let sent = self.settle_out(id, "sent", |out| {
            out.state = OutState::Queued;
            out.attempts = 0;
            out.next_attempt_ms = None;
            out.error = None;
            out.told = false;
        })?;
        self.note_out(&sent["message"], "sending");
        Ok(sent)
    }

    /// The person's word that it does not, also as `draft.discard`.
    pub(super) fn reject_out(&self, id: &str) -> Reply {
        let rejected = self.settle_out(id, "taken back", |out| out.state = OutState::Rejected)?;
        self.note_out(&rejected["message"], "discarded");
        Ok(rejected)
    }

    fn note_out(&self, out: &Value, outcome: &str) {
        let word = |key: &str| out[key].as_str().unwrap_or_default();
        self.audited(audit::PERSON, out["bot"].as_str(), "draft", format!("channel draft {} to {}", word("id"), word("link")), outcome);
    }

    fn settle_out(&self, id: &str, what: &str, change: impl FnOnce(&mut Outgoing)) -> Reply {
        let mut store = self.store();
        let state = store.channels.out(id)?.state;
        let still = match what {
            "sent" => matches!(state, OutState::Waiting | OutState::Failed | OutState::Unsure),
            _ => matches!(state, OutState::Waiting | OutState::Queued | OutState::Failed | OutState::Unsure),
        };
        if !still {
            return Err(ServiceError::new("conflict", format!("it is {} and cannot be {what}", json!(state).as_str().unwrap_or_default())));
        }
        let out = store.channels.change(id, self.now(), change)?;
        Ok(json!({ "message": out }))
    }

    // Anybody's

    /// Posts something nobody asked for there. A bot's waits for the person.
    pub(super) fn channel_send(&self, params: Params) -> Reply {
        params.only(&["link", "text", "bot", "client_id", "caller"])?;
        let owner = self.owner(&params)?;
        if matches!(owner, Some((TASK_LABEL, _))) {
            return Err(ServiceError::new("not_allowed", "a subagent cannot post in channels; say so in your report"));
        }
        let bot = match (params.optional::<String>("bot")?, owner) {
            (Some(bot), Some((BOT_LABEL, own))) if bot != own => {
                return Err(ServiceError::new("not_allowed", format!("{own} can only post as itself")));
            }
            (Some(bot), _) | (None, Some((_, bot))) => Some(bot),
            (None, None) => None,
        };
        let text = params.text("text")?;
        validate_text(&text)?;
        let mut store = self.store();
        let (connection, link) = store.channels.named(&params.text("link")?)?;
        let (connection, link) = (connection.id.clone(), link.clone());
        if let Some(bot) = &bot {
            registry::load(&self.home, bot)?;
            if !link.reader.is(&store, bot) {
                return Err(ServiceError::new("not_allowed", format!("{} is not linked to {bot}", link.name)));
            }
        }
        let reason = match &bot {
            Some(bot) => Some(format!("{bot} wants to post this; nobody there asked for it")),
            None => secret(&text),
        };
        let key = params.optional::<String>("client_id")?.map(|key| format!("send:{}:{key}", bot.as_deref().unwrap_or(USER)));
        let new = NewOutgoing { key, connection, link: link.name, to: link.place, bot, text, reason, ..NewOutgoing::default() };
        let (out, duplicate) = store.channels.send(new, self.now())?;
        Ok(json!({ "message": out, "duplicate": duplicate }))
    }

    /// What a bot can post to.
    pub(super) fn channel_links(&self, params: Params) -> Reply {
        params.only(&["bot"])?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        let store = self.store();
        let of_it = store.channels.links().filter(|(_, l)| l.reader.is(&store, &bot));
        let links: Vec<_> = of_it.map(|(c, l)| json!({ "name": l.name, "messenger": c.messenger, "reader": l.reader })).collect();
        Ok(json!({ "links": links }))
    }

    fn connection_json(&self, connection: &Connection) -> Reply {
        let mut json = to_json(connection)?;
        let line = self.lines.0.lock().unwrap();
        let (state, error, since) = match line.get(&connection.id) {
            Some(line) => (line.state, line.error.clone(), Some(line.since.clone())),
            None => ("offline", None, None),
        };
        let capabilities = match line.get(&connection.id).and_then(|line| line.adapter.as_ref()) {
            Some(adapter) => adapter.capabilities(),
            None => connection.messenger.capabilities(),
        };
        json["state"] = json!(state);
        json["error"] = json!(error);
        json["since"] = json!(since);
        json["capabilities"] = to_json(&capabilities)?;
        json["caught_up"] = json!(self.caught.0.lock().unwrap().get(&connection.id));
        json["turned_away"] = json!(self.turned.0.lock().unwrap().get(&connection.id));
        // Also what a link's file leaves out when there is none.
        for link in json["links"].as_array_mut().into_iter().flatten() {
            for (key, none) in [("owners", json!([])), ("cursor", Value::Null)] {
                if link.get(key).is_none() {
                    link[key] = none;
                }
            }
        }
        Ok(json)
    }

    // In

    /// A turn that somebody outside begins is asked about like one of a bot
    /// at `ask`, whatever its bot does without asking otherwise (see
    /// `sessions`). Only a bot that cannot be held to that is kept from
    /// channels: one whose program runs in a terminal with `edits` or
    /// `auto`, or was told to approve everything.
    fn held(&self, store: &Store, reader: &Reader) -> Result<(), ServiceError> {
        let bots = match reader {
            Reader::Bot(bot) => vec![bot.clone()],
            Reader::Room(room) => store.rooms.get(room)?.members.clone(),
        };
        for bot in bots {
            if !registry::load(&self.home, &bot)?.held_outside() {
                let error = format!(
                    "{bot} does things without asking you, and where it runs it cannot be made to ask for a turn that somebody outside began, \
                     so it cannot be linked to a channel. Run it without a terminal (bot update {bot} --driver structured), or with balanced or ask"
                );
                return Err(ServiceError::new("not_allowed", error));
            }
        }
        Ok(())
    }

    /// `Ok` also for what is not wanted: it need not come again. The files
    /// of a message are fetched over the connection's own adapter.
    pub fn take(&self, connection: &str, message: Incoming) -> Result<(), ServiceError> {
        let adapter = self.lines.0.lock().unwrap().get(connection).and_then(|line| line.adapter.clone());
        self.take_with(connection, message, adapter.as_deref())
    }

    /// The same with the adapter to fetch files with; without one, a
    /// message's files are named to the bot and not taken.
    pub fn take_with(&self, connection: &str, message: Incoming, adapter: Option<&dyn Adapter>) -> Result<(), ServiceError> {
        match message.kind {
            MessageKind::Message => {
                // Before the store is held: fetching takes its time.
                let files = self.files_of(connection, &message, adapter);
                self.take_message(connection, message, files)
            }
            MessageKind::Edit | MessageKind::Delete | MessageKind::Reaction => self.take_change(connection, message),
        }
    }

    fn take_message(&self, connection: &str, message: Incoming, files: Files) -> Result<(), ServiceError> {
        let now = self.now();
        let mut store = self.store();
        let Ok(connection) = store.channels.connection(connection).cloned() else { return Ok(()) };
        let turn_away = |why: &str| {
            let mut all = self.turned.0.lock().unwrap();
            let seen = all.entry(connection.id.clone()).or_default();
            // Ids only: what they wrote is not for anybody here.
            let link = connection.link(&message.place).map(|link| &link.name);
            seen.retain(|s| ["channel", "link", "from", "why"].map(|key| &s[key]) != [&json!(message.place.channel), &json!(link), &json!(message.from), &json!(why)]);
            seen.push_front(json!({ "channel": message.place.channel, "link": link, "from": message.from, "why": why, "at": time::rfc3339(now) }));
            seen.truncate(SEEN);
            Ok(())
        };
        let received = store.channels.received(&connection.id);
        let known = received.iter().rfind(|r| r.outer_id == message.id).cloned();
        // One that comes again goes where it went first, whatever else is linked since. Once it is
        // answered, or its link was taken away, it goes nowhere.
        let link = match &known {
            Some(known) => match connection.links.iter().find(|l| known.open && l.name == known.link && l.reader == known.reader) {
                Some(link) => link.clone(),
                None => return Ok(()),
            },
            None => match connection.link(&message.place) {
                Some(link) => link.clone(),
                None => return turn_away("the channel is not linked"),
            },
        };
        // How far the link was read, for what is fetched after the daemon was
        // off. Also past what is not wanted: it is not wanted then either.
        let cursor = message.external_id.clone().unwrap_or_else(|| message.id.clone());
        // Not while what was missed in the link is still to be fetched: a
        // cursor that is moved here would pass it. Then `catch_up` moves it.
        let read = |store: &mut Store| {
            match link.cursor {
                Some(_) if self.behind.hold(&connection.id, &link.name, &cursor) => return,
                Some(_) => {}
                None => self.behind.began(&connection.id, &link.name),
            }
            if let Err(e) = store.channels.set_cursor(&link.name, Some(&cursor), now) {
                eprintln!("nightherd-botd: channel {}: cannot note how far {} was read: {e}", connection.id, link.name);
            }
        };
        if !link.allow.contains(&message.from) {
            read(&mut store);
            return turn_away("not allowed to write here");
        }
        if known.is_none() {
            if !addressed(&link, received, &message) {
                read(&mut store);
                return Ok(());
            }
            // A file alone is something to read, too.
            if message.text.trim().is_empty() && files.attachments.is_empty() && files.notes.is_empty() {
                read(&mut store);
                return Ok(());
            }
            let lately = received.iter().filter(|r| r.link == link.name && now.saturating_sub(r.at_ms) < HOUR_MS).count();
            if lately >= link.per_hour as usize {
                read(&mut store);
                return turn_away("too many messages in an hour");
            }
        }
        match self.held(&store, &link.reader) {
            // It could not be read just now: the messenger sends the message again.
            Err(e) if e.code == "io" => return Err(e),
            Err(e) => {
                read(&mut store);
                return turn_away(&e.message);
            }
            Ok(()) => {}
        }
        let new = known.is_none();
        let received = known.unwrap_or_else(|| Received {
            id: new_message_id(now),
            outer_id: message.id.clone(),
            link: link.name.clone(),
            reader: link.reader.clone(),
            reply_to: message.reply_to.clone(),
            from: message.from.clone(),
            open: true,
            room_seq: 0,
            at_ms: now,
            kind: message.kind,
            external_id: message.external_id.clone(),
            attachments: if link.allow_attachments { message.attachments.clone() } else { Vec::new() },
        });
        if !store.channels.received(&connection.id).iter().any(|r| r.id == received.id) {
            store.channels.save_received(&connection.id, received.clone(), now)?;
        }
        let owner = link.owners.contains(&message.from);
        // The person's own word to stop, to a bot with something to stop, is
        // not for the bot to read: the bot is stopped, and they are told how it went.
        // Nobody else's word does that, whoever they say they are.
        if let (Reader::Bot(bot), true, true) = (&link.reader, new, owner && work::asks_to_stop(&message.text)) {
            drop(store);
            if self.has_work(bot) {
                let mut store = self.store();
                store.channels.close(&received.id, now)?;
                read(&mut store);
                drop(store);
                let asked = format!("You asked to stop, in {}.", link.name);
                let text = self.stop_for(bot, &asked)?;
                let new = NewOutgoing {
                    key: Some(format!("stop:{}", received.id)),
                    connection: connection.id.clone(),
                    link: link.name.clone(),
                    to: message.reply_to.clone(),
                    bot: Some(bot.clone()),
                    text,
                    ..NewOutgoing::default()
                };
                self.queue_out(&mut self.store(), new)?;
                return Ok(());
            }
            store = self.store();
        }
        // Also for one that is known: a crash may have come between the two logs. Under the same id it is there once.
        let title = connection.messenger.title();
        let given = match &link.reader {
            Reader::Bot(bot) => {
                let new = NewMessage {
                    bot: bot.clone(),
                    kind: Kind::Channel,
                    from: message.from.clone(),
                    text: frame(title, &link, &message, &files.notes),
                    message_id: Some(received.id.clone()),
                    client_id: None,
                    trail: None,
                    origin: None,
                    hand_off: false,
                };
                store.enqueue_attached(new, files.attachments, now, MAX_TEXT_BYTES).map(drop).map_err(ServiceError::from)
            }
            Reader::Room(room) => {
                let mut text = message.text.clone();
                for note in &files.notes {
                    text.push_str(&format!("\n[{note}]"));
                }
                let new = NewRoomMessage {
                    message_id: received.id.clone(),
                    client_id: None,
                    from: USER.into(),
                    text,
                    hop: 0,
                    turn_id: None,
                    via: Some(Via { messenger: title.into(), link: link.name.clone(), from: message.from.clone() }),
                    attachments: files.attachments,
                };
                self.post(&mut store, room, new).map(drop)
            }
        };
        match given {
            // Too long: it would be every time.
            Err(e) if e.code == "invalid" => {
                store.channels.close(&received.id, now)?;
                read(&mut store);
                turn_away(&e.message)
            }
            Ok(()) => {
                read(&mut store);
                Ok(())
            }
            given => given,
        }
    }

    /// Takes the files of a message in as blobs: only of one that is new,
    /// from somebody who may write there, where files are taken, and that
    /// the link reads at all. One that cannot be had is named with why, and
    /// the message goes on without it.
    fn files_of(&self, connection: &str, message: &Incoming, adapter: Option<&dyn Adapter>) -> Files {
        let mut files = Files::default();
        if message.attachments.is_empty() {
            return files;
        }
        let taken = {
            let store = self.store();
            let Ok(connection) = store.channels.connection(connection) else { return files };
            let received = store.channels.received(&connection.id);
            let known = received.iter().any(|r| r.outer_id == message.id);
            let link = connection.link(&message.place).filter(|link| !known && link.allow.contains(&message.from) && addressed(link, received, message));
            let Some(link) = link else { return files };
            link.allow_attachments
        };
        for (i, file) in message.attachments.iter().enumerate() {
            let name = blobs::safe_name(&file.name);
            if !taken {
                files.notes.push(format!("the file {name} came with it and was not taken: files are off for this channel"));
                continue;
            }
            if i >= MAX_ATTACHMENTS {
                files.notes.push(format!("{} more files came with it and were not taken: a message has at most {MAX_ATTACHMENTS}", message.attachments.len() - i));
                break;
            }
            match self.fetched(file, adapter) {
                Ok(attachment) => files.attachments.push(attachment),
                Err(why) => files.notes.push(format!("the file {name} came with it and was not taken: {why}")),
            }
        }
        files
    }

    /// One file of a message as a blob, or why it is none. Never more than a blob holds.
    fn fetched(&self, file: &IncomingAttachment, adapter: Option<&dyn Adapter>) -> Result<Attachment, String> {
        let too_big = || format!("it is larger than {}", blobs::size(MAX_BLOB_BYTES));
        if file.size_bytes.is_some_and(|bytes| bytes > MAX_BLOB_BYTES) {
            return Err(too_big());
        }
        let adapter = adapter.ok_or("the connection is not up")?;
        // The error is the adapter's own, which never has a token in it.
        let (bytes, _, _) = adapter.fetch_file(&file.url).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_BLOB_BYTES {
            return Err(too_big());
        }
        // Through a file of the daemon's own, which nobody else reads: the
        // store of blobs takes files, and keeps them by what they are.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = self.home.state_dir().join("channels").join(format!(".in-{}-{n}.tmp", std::process::id()));
        let kept = fs::write(&path, &bytes).and_then(|()| self.blobs().add(&path, Some(&file.name)));
        let _ = fs::remove_file(&path);
        kept.map_err(|e| format!("it could not be kept ({})", e.kind()))
    }

    /// An edit, a delete or a reaction: only about a message that was taken
    /// in here, from somebody who may still write there. It shows at that
    /// message in the chat, and begins no turn: a bot that has read the
    /// message is told with its next turn that it changed.
    fn take_change(&self, connection: &str, message: Incoming) -> Result<(), ServiceError> {
        let now = self.now();
        let store = self.store();
        let Ok(connection) = store.channels.connection(connection).cloned() else { return Ok(()) };
        let Some(target) = message.target_id.as_deref() else { return Ok(()) };
        let Some(original) = store.channels.by_external_id(&connection.id, &message.place.channel, target).cloned() else { return Ok(()) };
        let Some(link) = connection.links.iter().find(|l| l.name == original.link && l.reader == original.reader) else { return Ok(()) };
        if !link.allow.contains(&message.from) {
            return Ok(());
        }
        // What somebody wrote is theirs alone to change or take back.
        if message.kind != MessageKind::Reaction && message.from != original.from {
            return Ok(());
        }
        let entry = message_entry(&original.id);
        match (&original.reader, message.kind) {
            (reader, MessageKind::Reaction) => {
                drop(store);
                let Some(emoji) = message.reaction.as_deref().map(str::trim).filter(|emoji| !emoji.is_empty()) else { return Ok(()) };
                // Slack names its emoji, Telegram sends them as they are.
                let emoji: String = match emoji.is_ascii() {
                    true => format!(":{}:", emoji.trim_matches(':')),
                    false => emoji.to_owned(),
                };
                let emoji: String = emoji.chars().take(MAX_REACTION_CHARS).collect();
                let conv = match reader {
                    Reader::Bot(bot) => bot_conv(bot),
                    Reader::Room(room) => room_conv(room),
                };
                // Twice is once. An entry that is gone, or full, takes none.
                if let Err(e) = self.timeline.react(&conv, &entry, &emoji, &format!("channel:{}", message.from), true, &self.at()) {
                    eprintln!("nightherd-botd: channel {}: a reaction in {} is not shown: {e}", connection.id, link.name);
                }
                Ok(())
            }
            (Reader::Bot(bot), MessageKind::Edit) => {
                let Some(known) = store.get(bot, &original.id).filter(|m| !m.deleted).cloned() else { return Ok(()) };
                // As it was framed when it came, with what it says now.
                let now_says = Incoming { id: original.outer_id.clone(), reply_to: original.reply_to.clone(), from: original.from.clone(), ..message };
                let text = frame(connection.messenger.title(), link, &now_says, &[]);
                if text == known.text || now_says.text.trim().is_empty() || validate_text(&text).is_err() {
                    return Ok(());
                }
                let mut store = store;
                store.edit(bot, &original.id, text, now)?;
                drop(store);
                let conv = bot_conv(bot);
                self.said_changed(&conv, &entry);
                // One that still waits is read as it is now.
                if was_read(known.state) {
                    self.noted(bot, since::What::Edited, &conv, &entry, &known.created_at);
                }
                Ok(())
            }
            (Reader::Bot(bot), MessageKind::Delete) => {
                let Some(known) = store.get(bot, &original.id).filter(|m| !m.deleted).cloned() else { return Ok(()) };
                let mut store = store;
                // One that still waits is never read, and nothing is answered to what is gone.
                store.delete(bot, &original.id, now)?;
                store.channels.close(&original.id, now)?;
                drop(store);
                let conv = bot_conv(bot);
                self.said_changed(&conv, &entry);
                if was_read(known.state) {
                    self.noted(bot, since::What::Deleted, &conv, &entry, &known.created_at);
                }
                Ok(())
            }
            (Reader::Room(room), MessageKind::Edit) => {
                let said = store.rooms.messages(room).ok().and_then(|all| all.iter().rfind(|m| m.message_id == original.id && !m.deleted).cloned());
                let Some(said) = said else { return Ok(()) };
                if message.text == said.text || message.text.trim().is_empty() || validate_text(&message.text).is_err() {
                    return Ok(());
                }
                self.room_said_edited(store, room, &original.id, &message.text).map(drop)
            }
            (Reader::Room(room), MessageKind::Delete) => {
                let said = store.rooms.messages(room).ok().and_then(|all| all.iter().rfind(|m| m.message_id == original.id && !m.deleted).cloned());
                let Some(said) = said else { return Ok(()) };
                let mut store = store;
                store.channels.close(&original.id, now)?;
                self.room_said_deleted(store, room, &said).map(drop)
            }
            (_, MessageKind::Message) => Ok(()),
        }
    }

    // After the daemon was off

    /// Fetches what was written in the connection's links since each was
    /// last read, where the messenger has a way to, the oldest first. What
    /// is new enough (`catch_up_s`) is taken in like any message. What is
    /// older is not answered by itself: the link is read past it, and the
    /// person is told in the chat of its bot how much there was, before
    /// anything newer is taken in. A message that is here already is looked
    /// at for whether its text changed. Returns what was found, link by
    /// link, with `more` where not all of it could be fetched this time.
    /// When it fails, the links are read as far as it got.
    ///
    /// A look reads on from where it got to itself, and a message that
    /// comes in meanwhile does not move the link's cursor (see `Behind`):
    /// only when the look reached the end of the link is the cursor put at
    /// the newest of both.
    pub fn catch_up(&self, connection: &str, adapter: &dyn Adapter) -> Result<Value, ServiceError> {
        let now = self.now();
        let (messenger, links) = {
            let store = self.store();
            let connection = store.channels.connection(connection)?;
            (connection.messenger, connection.links.iter().filter(|link| link.cursor.is_some()).cloned().collect::<Vec<_>>())
        };
        let backfill = adapter.capabilities().backfill;
        let (mut found, mut failed, mut behind) = (Vec::new(), None, false);
        for link in links.into_iter().filter(|_| backfill) {
            let (mut recovered, mut older, mut more, mut error) = (0, 0, false, None);
            // How far this look read the link: each round reads on from where
            // the one before ended, whatever came in meanwhile.
            let (mut since, mut ups) = (link.cursor.clone(), self.behind.ups(connection));
            self.behind.look(connection, &link.name);
            for round in 0..CATCH_UP_ROUNDS {
                if self.store().channels.named(&link.name).is_err() {
                    break;
                }
                ups = self.behind.ups(connection);
                let link = Link { cursor: since.clone(), ..link.clone() };
                let (mut counts, mut reached) = ((0, 0), None);
                let went = self.catch_up_round(connection, adapter, messenger, &link, (now, round), (&mut counts, &mut reached));
                (recovered, older) = (recovered + counts.0, older + counts.1);
                match went {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => error = Some(e),
                    Err(e) => {
                        error = Some(e.message.clone());
                        failed = Some(e);
                    }
                }
                // Nothing new was read: that was all.
                more = error.is_none() && reached.is_some();
                since = reached.or(since);
                if !more {
                    break;
                }
            }
            // At its end, the link is read as far as what came in meanwhile, if that is further.
            let whole = error.is_none() && !more;
            behind |= !whole;
            let live = self.behind.looked(connection, &link.name, whole.then_some(ups));
            if let Some(Err(e)) = live.map(|live| self.store().channels.set_cursor(&link.name, Some(&live), now)) {
                eprintln!("nightherd-botd: channel {connection}: cannot note how far {} was read: {e}", link.name);
            }
            let mut one = match error {
                Some(error) => json!({ "link": link.name, "error": error }),
                None => json!({ "link": link.name, "recovered": recovered, "older": older }),
            };
            if more {
                one["more"] = json!(true);
            }
            found.push(one);
            if failed.is_some() {
                break;
            }
        }
        let found = json!({ "at": time::rfc3339(now), "links": found });
        self.caught.0.lock().unwrap().insert(connection.to_owned(), found.clone());
        // What is left is looked for again by itself (see `channels_all`), also when the person asked for this look.
        if let Some(line) = self.lines.0.lock().unwrap().get_mut(connection).filter(|_| behind) {
            line.caught = false;
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(found),
        }
    }

    /// One answer of the messenger about a link, from its cursor on. Counts
    /// into `counts` what was taken in and what was too old, and says in
    /// `reached` how far past that cursor the link is read now, if at all.
    /// The inner error is the messenger's: nothing was read then.
    fn catch_up_round(&self, connection: &str, adapter: &dyn Adapter, messenger: Messenger, link: &Link, (now, round): (u64, usize), (counts, reached): (&mut (usize, usize), &mut Option<String>)) -> Result<Result<(), String>, ServiceError> {
        let since = link.cursor.as_deref();
        let mut missed = match adapter.backfill(&link.place, since, CATCH_UP_LIMIT) {
            Ok(missed) => missed,
            Err(e) => return Ok(Err(e.to_string())),
        };
        let written = |message: &Incoming| message.kind == MessageKind::Message;
        // An answer that is not all of it has the oldest. Nothing later than
        // the last of such an answer is read now, or the cursor would pass
        // what was left out. An answer about the channel counts as such
        // whenever it has something: the next round shows whether it was all.
        let mut until = missed.iter().rev().find(|message| written(message)).map(|last| last.at_ms.unwrap_or(0));
        // A channel's history has the replies only of threads that began
        // since. The threads that are known from before are asked for by themselves.
        for thread in self.known_threads(connection, link, &missed) {
            let replies = match adapter.backfill(&Place { channel: link.place.channel.clone(), thread: Some(thread) }, since, CATCH_UP_LIMIT) {
                Ok(replies) => replies,
                // It is gone, or not to be read: as before it was known. The link's own messages are still read.
                Err(ChannelError::Refused(_)) => continue,
                Err(e) => return Ok(Err(e.to_string())),
            };
            if let Some(last) = replies.last().filter(|_| replies.len() >= CATCH_UP_LIMIT) {
                until = Some(until.unwrap_or(u64::MAX).min(last.at_ms.unwrap_or(0)));
            }
            missed.extend(replies);
        }
        missed.retain(|message| !written(message) || until.is_none_or(|until| message.at_ms.is_none_or(|at| at <= until)));
        // The oldest first, each once. One that does not say when it was written is not taken for new.
        missed.sort_by_key(|message| message.at_ms);
        let mut seen = std::collections::HashSet::new();
        missed.retain(|message| seen.insert(message.id.clone()));
        let recent = |message: &Incoming| message.at_ms.is_some_and(|at| now.saturating_sub(at) <= link.catch_up_s.saturating_mul(1000));
        let known = |id: &str| self.store().channels.received(connection).iter().any(|r| r.outer_id == id);
        let own = |message: &Incoming| self.store().channels.connection(connection).is_ok_and(|c| c.link(&message.place).is_some_and(|of| of.name == link.name));
        let place_of = |message: &Incoming| message.external_id.clone().unwrap_or_else(|| message.id.clone());
        let mut read_to = |past: &str| {
            self.store().channels.set_cursor(&link.name, Some(past), now)?;
            if since.is_none_or(|since| after(past, since)) {
                *reached = Some(past.to_owned());
            }
            Ok::<(), ServiceError>(())
        };

        // First what is too old: the link is read past it and the person is
        // told, whatever becomes of the newer ones afterwards.
        let first_recent = missed.iter().position(|message| written(message) && recent(message)).unwrap_or(missed.len());
        let newer = missed.split_off(first_recent);
        let (mut older, mut past) = (Vec::new(), None);
        for message in missed {
            if !written(&message) {
                self.take_with(connection, message, Some(adapter))?;
                continue;
            }
            // Also past what another link reads, a thread's own: that is never this one's to handle.
            past = Some(place_of(&message));
            if !own(&message) {
                continue;
            }
            if known(&message.id) {
                self.take_if_edited(connection, message, adapter)?;
            } else if link.allow.contains(&message.from) {
                // Only who may write there counts: the others would have been turned away.
                older.push(message.from);
            }
        }
        if let Some(past) = past.take() {
            read_to(&past)?;
        }
        if !older.is_empty() {
            self.tell_missed(messenger, link, &older, now, round)?;
            counts.1 += older.len();
        }
        let take_newer = || {
            for message in newer {
                if !written(&message) {
                    self.take_with(connection, message, Some(adapter))?;
                    continue;
                }
                let (id, at) = (message.id.clone(), place_of(&message));
                if own(&message) && known(&id) {
                    self.take_if_edited(connection, message, adapter)?;
                } else if own(&message) {
                    self.take_with(connection, message, Some(adapter))?;
                    counts.0 += usize::from(known(&id));
                }
                past = Some(at);
            }
            Ok::<(), ServiceError>(())
        };
        let went = take_newer();
        // Also past what was here already, or it would be fetched every time.
        // And as far as it got when one could not be taken in.
        if let Some(past) = past {
            read_to(&past)?;
        }
        went.map(Ok)
    }

    /// The threads of a channel link that something was last received or
    /// sent in, the latest first, without those that `missed` has from
    /// their beginning and those that have a link of their own.
    fn known_threads(&self, connection: &str, link: &Link, missed: &[Incoming]) -> Vec<String> {
        if link.place.thread.is_some() {
            return Vec::new();
        }
        let store = self.store();
        let Ok(of) = store.channels.connection(connection) else { return Vec::new() };
        let here = |place: &Place| place.channel == link.place.channel;
        let received = store.channels.received(connection).iter().filter(|r| r.link == link.name && here(&r.reply_to)).map(|r| (r.at_ms, &r.reply_to.thread));
        let sent = store.channels.outgoing().filter(|o| o.connection == connection && o.link == link.name && here(&o.to)).map(|o| (time::parse(&o.created_at).unwrap_or(0), &o.to.thread));
        let mut threads: Vec<(u64, &String)> = received.chain(sent).filter_map(|(at, thread)| Some((at, thread.as_ref()?))).collect();
        threads.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let mut known: Vec<String> = Vec::new();
        for (_, thread) in threads {
            let began_since = missed.iter().any(|message| message.kind == MessageKind::Message && message.external_id.as_ref() == Some(thread));
            let own = of.link(&Place { channel: link.place.channel.clone(), thread: Some(thread.clone()) }).is_some_and(|of| of.name == link.name);
            if known.len() < KNOWN_THREADS && !began_since && own && !known.contains(thread) {
                known.push(thread.clone());
            }
        }
        known
    }

    /// A message that is here already and was fetched again: when it says
    /// something else now, it was edited while nobody listened, and is taken as that edit.
    fn take_if_edited(&self, connection: &str, message: Incoming, adapter: &dyn Adapter) -> Result<(), ServiceError> {
        let edit = {
            let store = self.store();
            let Some(original) = store.channels.received(connection).iter().rfind(|r| r.outer_id == message.id) else { return Ok(()) };
            let said = match &original.reader {
                Reader::Bot(bot) => store.get(bot, &original.id).filter(|m| !m.deleted).and_then(|m| said_outside(&m.text)),
                Reader::Room(room) => store.rooms.messages(room).ok().and_then(|all| all.iter().rfind(|m| m.message_id == original.id && !m.deleted).map(|m| m.text.clone())),
            };
            // A room's has, after the text, what became of its files.
            let same = |said: &str| said == message.text || said.strip_prefix(&message.text[..]).is_some_and(|rest| rest.starts_with("\n["));
            let (Some(said), Some(target)) = (said, original.external_id.clone()) else { return Ok(()) };
            if message.text.trim().is_empty() || same(&said) {
                return Ok(());
            }
            Incoming { id: format!("{}:edit", message.id), kind: MessageKind::Edit, target_id: Some(target), ..message }
        };
        self.take_with(connection, edit, Some(adapter))
    }

    /// A note for the person in the chat of the link's bot, or of the bot
    /// that hosts its room: so many messages were too old to answer.
    /// Nothing of what they said: it is in the messenger.
    fn tell_missed(&self, messenger: Messenger, link: &Link, from: &[String], now: u64, round: usize) -> Result<(), ServiceError> {
        let mut store = self.store();
        let bot = match &link.reader {
            Reader::Bot(bot) => Some(bot.clone()),
            Reader::Room(room) => store.rooms.get(room).ok().and_then(|room| room.default_host.clone().or_else(|| room.members.first().cloned())),
        };
        let Some(bot) = bot else { return Ok(()) };
        let mut who: Vec<&str> = Vec::new();
        for id in from {
            if !who.contains(&id.as_str()) {
                who.push(id);
            }
        }
        let more = who.len().saturating_sub(MISSED_NAMED);
        let mut names = who.iter().take(MISSED_NAMED).copied().collect::<Vec<_>>().join(", ");
        if more > 0 {
            names.push_str(&format!(" and {more} more"));
        }
        let (count, were) = match from.len() {
            1 => ("1 older message".to_owned(), "It was"),
            n => (format!("{n} older messages"), "They were"),
        };
        let text = format!(
            "While offline, {count} arrived in {} ({}) from {names}, more than {} before the daemon was back. {were} not answered: \
             read there what still matters, and answer it there or ask {bot} to.",
            link.name,
            messenger.title(),
            span(link.catch_up_s),
        );
        // One for each round of a look: all of them have the same `now`.
        let again = if round == 0 { String::new() } else { format!("-{round}") };
        store.notice(&bot, &format!("missed-{}-{now}{again}", link.name), &text, now)?;
        Ok(())
    }

    // Out

    /// Turns answers, rooms' messages and ends of routines into messages to send.
    pub fn channel_tick(&self) -> Result<(), ServiceError> {
        let now = self.now();
        let mut store = self.store();
        for (connection, received) in store.channels.open_ones() {
            match received.reader.clone() {
                Reader::Bot(bot) => self.answer_of(&mut store, &connection, received, &bot)?,
                Reader::Room(room) => self.room_said(&mut store, &connection, received, &room)?,
            }
        }
        let posts: Vec<_> = store.channels.links().filter(|(_, l)| l.notices).map(|(c, l)| (c.id.clone(), l.clone())).collect();
        for (connection, link) in posts {
            let Reader::Bot(bot) = &link.reader else { continue };
            let since = time::parse(&link.created_at).unwrap_or(now);
            let ended: Vec<_> = store.routines.all_runs().filter(|run| {
                let at = time::parse(&run.updated_at).unwrap_or(0);
                run.bot == *bot && matches!(run.state, RunState::Done | RunState::Failed) && !run.nothing_new && at >= since && now.saturating_sub(at) < OPEN_MS
            }).cloned().collect();
            for run in ended {
                let Some(routine) = store.routines.find(&run.routine).filter(|r| r.notify) else { continue };
                let text = match run.state {
                    RunState::Failed => format!("**{}** failed: {}", routine.name, run.error.as_deref().unwrap_or("no reason given")),
                    _ => format!("**{}**\n{}", routine.name, run.answer.as_deref().unwrap_or("Done.")),
                };
                let new = NewOutgoing {
                    key: Some(format!("run:{}:{}", run.id, link.name)),
                    connection: connection.clone(),
                    link: link.name.clone(),
                    to: link.place.clone(),
                    bot: Some(bot.clone()),
                    reason: if run.unsure { Some(UNSURE.into()) } else { secret(&text) },
                    text,
                    ..NewOutgoing::default()
                };
                self.queue_out(&mut store, new)?;
            }
        }
        Ok(())
    }

    fn answer_of(&self, store: &mut Store, connection: &str, received: Received, bot: &str) -> Result<(), ServiceError> {
        let now = self.now();
        if now.saturating_sub(received.at_ms) > OPEN_MS {
            return Ok(store.channels.close(&received.id, now)?);
        }
        let state = store.get(bot, &received.id).map(|m| m.state);
        let answer = store.answer(bot, &received.id).cloned();
        let Some(answer) = answer else {
            // One that is not there may have been cut off by a crash: the messenger sends it again.
            let over = matches!(state, Some(State::Cancelled | State::Failed));
            return if over { Ok(store.channels.close(&received.id, now)?) } else { Ok(()) };
        };
        let reason = if answer.failed {
            Some("the turn ended in an error, and this is what it said".into())
        } else if answer.screen {
            // Never sent by itself: it may hold anything that the terminal showed.
            Some(SCREEN.into())
        } else if !answer.sure {
            Some(UNSURE.into())
        } else {
            secret(&answer.text)
        };
        // What the bot showed in that turn goes along: its files and its last card.
        let (attachments, card) = self.shown_in(bot, &received.id);
        let new = NewOutgoing {
            key: Some(format!("answer:{}", received.id)),
            connection: connection.to_owned(),
            link: received.link.clone(),
            to: received.reply_to.clone(),
            bot: Some(bot.to_owned()),
            text: answer.text,
            reason,
            attachments,
            card,
        };
        match self.queue_out(store, new)? {
            true => Ok(store.channels.close(&received.id, now)?),
            false => Ok(()),
        }
    }

    /// Only what members said in the turn that the message from outside began.
    fn room_said(&self, store: &mut Store, connection: &str, received: Received, room: &str) -> Result<(), ServiceError> {
        let now = self.now();
        let late = now.saturating_sub(received.at_ms) > OPEN_MS;
        let Some(messages) = store.rooms.messages(room).ok().filter(|_| !late) else {
            return Ok(store.channels.close(&received.id, now)?);
        };
        let new: Vec<_> = messages.iter().filter(|m| m.turn_id == received.id && m.from != USER && m.seq > received.room_seq).cloned().collect();
        let mut last = None;
        for message in new {
            let seq = message.seq;
            let new = NewOutgoing {
                key: Some(format!("room:{}", message.message_id)),
                connection: connection.to_owned(),
                link: received.link.clone(),
                to: received.reply_to.clone(),
                reason: secret(&message.text),
                text: format!("**{}:** {}", message.from, message.text),
                bot: Some(message.from),
                ..NewOutgoing::default()
            };
            if !self.queue_out(store, new)? {
                break;
            }
            last = Some(seq);
        }
        if let Some(room_seq) = last {
            store.channels.save_received(connection, Received { room_seq, ..received }, now)?;
        }
        Ok(())
    }

    /// The files (by their blobs) and the last card that the bot put into
    /// its chat in the turn that `turn` began.
    fn shown_in(&self, bot: &str, turn: &str) -> (Vec<String>, Option<Value>) {
        let author = bot_conv(bot);
        let entries = self.timeline.entries(&author).unwrap_or_default();
        let of_turn = || entries.iter().filter(|entry| entry.turn.as_deref() == Some(turn) && entry.author == author && entry.body["deleted"] != true);
        let files = of_turn().filter(|entry| entry.kind == EntryKind::Attachment).flat_map(|entry| entry.body["attachments"].as_array().into_iter().flatten());
        let mut ids: Vec<String> = Vec::new();
        for id in files.filter_map(|file| file["id"].as_str()).filter(|id| blobs::is_id(id)) {
            if ids.len() < MAX_ATTACHMENTS && !ids.iter().any(|known| known == id) {
                ids.push(id.to_owned());
            }
        }
        let card = of_turn().rfind(|entry| entry.kind == EntryKind::Card).map(|entry| entry.body["card"].clone());
        (ids, card.filter(|card| card.is_object()))
    }

    /// The report of a routine's run that is for a channel
    /// (`deliver_to: channel:<link>`). It goes out by itself only where the
    /// person said that routines report (`notices`), in a link of its bot
    /// on a connection that is on. Anywhere else it waits for their word,
    /// like anything a bot posts unasked: a run has no standing permission
    /// to send.
    pub(super) fn report_to_channel(&self, store: &mut Store, routine: &Routine, run: &Run, name: &str, text: &str, unsure: bool) -> Result<Reported, ServiceError> {
        let Ok((connection, link)) = store.channels.named(name) else {
            return Ok(Reported::Not(format!("there is no channel link {name}")));
        };
        if !connection.enabled {
            return Ok(Reported::Not(format!("the connection of the channel link {name} is off")));
        }
        if !link.reader.is(store, &routine.bot) {
            return Ok(Reported::Not(format!("the channel link {name} is not one of {}", routine.bot)));
        }
        let (connection, link) = (connection.id.clone(), link.clone());
        let text = format!("**{}**\n{text}", routine.name);
        let reason = match link.notices {
            false => Some(format!("a routine ({}) wants to report here, and {name} takes no notices of routines by itself", routine.name)),
            true if unsure => Some(UNSURE.into()),
            true => secret(&text),
        };
        let waits = reason.is_some();
        // The same key as for a link with notices (see `channel_tick`): once, whoever is first.
        let new = NewOutgoing {
            key: Some(format!("run:{}:{}", run.id, link.name)),
            connection,
            link: link.name,
            to: link.place,
            bot: Some(routine.bot.clone()),
            text,
            reason,
            ..NewOutgoing::default()
        };
        match self.queue_out(store, new)? {
            false => Ok(Reported::Not(format!("too much already waits for you to go to {name}"))),
            true if waits => Ok(Reported::Waits),
            true => Ok(Reported::Queued),
        }
    }

    /// `false` while the bot has too much waiting already: it is tried again later.
    fn queue_out(&self, store: &mut Store, new: NewOutgoing) -> Result<bool, ServiceError> {
        match store.channels.send(new, self.now()) {
            Err(e) if e.kind() == io::ErrorKind::ResourceBusy => Ok(false),
            done => Ok(done.map(|_| true)?),
        }
    }

    /// Sends what is due on one connection, one after the other, each once.
    pub fn send_out(&self, connection: &str, adapter: &dyn Adapter, pace: Duration) -> Result<(), ServiceError> {
        loop {
            let now = self.now();
            let out = {
                let mut store = self.store();
                let mut held = Vec::new();
                let next = store.channels.outgoing().filter(|o| o.connection == connection && o.state == OutState::Queued).find(|o| {
                    // What was said first is read first.
                    let due = o.next_attempt_ms.is_none_or(|at| at <= now) && !held.contains(&&o.to);
                    if !due {
                        held.push(&o.to);
                    }
                    due
                });
                let Some(id) = next.map(|o| o.id.clone()) else { return Ok(()) };
                store.channels.change(&id, now, |out| {
                    out.state = OutState::Sending;
                    out.attempts += 1;
                    out.next_attempt_ms = None;
                })?
            };
            let mut result = Ok(());
            if out.attachments.is_empty() && out.card.is_none() {
                let parts = adapter.split(&out.text);
                for (i, part) in parts.iter().enumerate().skip(out.parts_sent) {
                    result = adapter.send(&out.to, part);
                    if result.is_err() {
                        break;
                    }
                    if i + 1 < parts.len() {
                        self.store().channels.change(&out.id, self.now(), |out| out.parts_sent = i + 1)?;
                    }
                    thread::sleep(pace);
                }
            } else {
                // With files or a card it is the adapter's to send as one:
                // it says `Unsure` once a part of it is posted.
                result = self.whole(adapter, &out).and_then(|message| adapter.send_message(&out.to, &message)).map(drop);
                thread::sleep(pace);
            }
            // Sending took its time, and what is to wait does so from here on.
            let now = self.now();
            let mut store = self.store();
            let linked = store.channels.named(&out.link).is_ok_and(|(_, link)| link.place.channel == out.to.channel);
            store.channels.change(&out.id, now, |out| {
                (out.state, out.error) = match result {
                    Ok(()) => (OutState::Sent, None),
                    Err(error) if !linked => (OutState::Rejected, Some(unlinked(matches!(error, ChannelError::Unsure(_)) || out.parts_sent > 0))),
                    Err(ChannelError::Later(error, after)) if out.attempts < MAX_ATTEMPTS => {
                        let wait = (RETRY_BASE_MS << out.attempts.min(10)).min(RETRY_MAX_MS);
                        out.next_attempt_ms = Some(now + after.unwrap_or(wait));
                        (OutState::Queued, Some(error))
                    }
                    Err(ChannelError::Later(error, _) | ChannelError::Refused(error)) => (OutState::Failed, Some(error)),
                    Err(ChannelError::Unsure(error)) => (OutState::Unsure, Some(error)),
                };
            })?;
        }
    }

    /// A message with its files, read from the blobs, and its card. Where
    /// the messenger shows no cards, the card is text; where it takes no
    /// files, the text says that some were left out.
    fn whole(&self, adapter: &dyn Adapter, out: &Outgoing) -> Result<OutgoingMessage, ChannelError> {
        let can = adapter.capabilities();
        let mut message = OutgoingMessage { text: out.text.clone(), ..OutgoingMessage::default() };
        match &out.card {
            Some(card) if can.cards => message.card = Some(card.clone()),
            Some(card) => {
                let text = card_text(card);
                if !text.is_empty() {
                    message.text = format!("{}\n\n{text}", message.text).trim().to_owned();
                }
            }
            None => {}
        }
        if !can.attachments {
            if !out.attachments.is_empty() {
                message.text.push_str(&format!("\n\n({} files are not shown here.)", out.attachments.len()));
            }
            return Ok(message);
        }
        let gone = |what: &str| ChannelError::Refused(format!("a file of it {what}"));
        let blobs = self.blobs();
        for id in &out.attachments {
            let file = blobs.get(id).ok().flatten().ok_or_else(|| gone("is no longer kept"))?;
            // Only the bytes that were put into the chat.
            let bytes = blobs::read_given(Path::new(&file.path), &file.sha256).map_err(|_| gone("cannot be read"))?;
            message.attachments.push(OutgoingAttachment { name: file.name, mime_type: Some(file.mime), bytes });
        }
        Ok(message)
    }

    // Connections

    fn hang_up(&self, id: &str) {
        if let Some(line) = self.lines.0.lock().unwrap().remove(id) {
            line.stop.store(true, Ordering::Relaxed);
        }
        self.behind.forget(id);
    }

    pub(super) fn hang_up_all(&self) {
        for (id, line) in self.lines.0.lock().unwrap().drain() {
            line.stop.store(true, Ordering::Relaxed);
            self.behind.forget(&id);
        }
    }

    fn note_line(&self, id: &str, state: &'static str, error: Option<String>) {
        if let Some(line) = self.lines.0.lock().unwrap().get_mut(id) {
            if line.state != state || line.error != error {
                line.since = time::rfc3339(self.now());
            }
            (line.state, line.error) = (state, error);
        }
    }

    /// The daemon's look at all channels: connects what is not, and sends what is due.
    pub(super) fn channels_all(self: &Arc<Self>) {
        if let Err(e) = self.channel_tick() {
            eprintln!("nightherd-botd: channels: {}", e.message);
        }
        let wanted: Vec<_> = self.store().channels.connections().filter(|c| c.enabled).map(|c| (c.id.clone(), c.messenger)).collect();
        for (id, messenger) in wanted {
            let known = {
                let lines = self.lines.0.lock().unwrap();
                let fine = |line: &&Line| line.adapter.is_some() || self.now().saturating_sub(line.dialed_ms) < DIAL_AGAIN_MS;
                lines.get(&id).filter(fine).map(|line| line.adapter.clone())
            };
            let adapter = match known {
                None => self.dial(&id, messenger),
                Some(adapter) => adapter,
            };
            // Once it is connected: what was written while it was not. Apart, since it asks the messenger.
            // Until one look fetched all of it: one that failed is tried again later.
            let look = adapter.as_ref().filter(|adapter| adapter.capabilities().backfill).and_then(|_| {
                let now = self.now();
                let mut lines = self.lines.0.lock().unwrap();
                let line = lines.get_mut(&id).filter(|line| line.state == "connected" && !line.caught && !line.catching && now >= line.catch_again_ms)?;
                line.catching = true;
                Some((line.stop.clone(), line.ups))
            });
            if let (Some(adapter), Some((line, ups))) = (adapter.clone(), look) {
                let (service, id) = (Arc::clone(self), id.clone());
                thread::spawn(move || {
                    let slot = format!("channel-missed:{id}");
                    let clean = Flushing::begin(&service.tending, &slot).is_some_and(|_looking| match service.catch_up(&id, &*adapter) {
                        Ok(found) => !found["links"].as_array().into_iter().flatten().any(|link| link.get("error").is_some() || link["more"] == true),
                        Err(e) => {
                            eprintln!("nightherd-botd: channel {id}: what was missed could not be fetched: {}", e.message);
                            false
                        }
                    });
                    service.looked_for_missed(&id, &line, ups, clean);
                });
            }
            let due = self.store().channels.outgoing().any(|o| o.connection == id && o.state == OutState::Queued);
            let slot = format!("channel:{id}");
            if let Some(adapter) = adapter.filter(|_| due && !self.tending.taken(&slot)) {
                let service = Arc::clone(self);
                thread::spawn(move || {
                    let Some(_sending) = Flushing::begin(&service.tending, &slot) else { return };
                    if let Err(e) = service.send_out(&id, &*adapter, PACE) {
                        eprintln!("nightherd-botd: channel {id}: {}", e.message);
                    }
                });
            }
        }
    }

    /// A look for what was missed is over. Only one that fetched all of it,
    /// and began after the connection last came up, need not be done again.
    fn looked_for_missed(&self, id: &str, line: &Arc<AtomicBool>, ups: u64, clean: bool) {
        let now = self.now();
        let mut lines = self.lines.0.lock().unwrap();
        let Some(line) = lines.get_mut(id).filter(|of| Arc::ptr_eq(&of.stop, line)) else { return };
        line.catching = false;
        if clean {
            (line.caught, line.catch_failures) = (line.ups == ups, 0);
        } else if line.ups == ups {
            line.catch_again_ms = now + (CATCH_AGAIN_MS << line.catch_failures.min(4)).min(RETRY_MAX_MS);
            line.catch_failures += 1;
        }
    }

    /// Starts to listen, and goes on until it is hung up.
    fn dial(self: &Arc<Self>, id: &str, messenger: Messenger) -> Option<Arc<dyn Adapter>> {
        let stop = Arc::new(AtomicBool::new(false));
        // First, for `hang_up` to find: what is read below may be replaced meanwhile.
        let line = Line { stop: stop.clone(), adapter: None, state: "connecting", error: None, since: time::rfc3339(self.now()), dialed_ms: self.now(), caught: false, catching: false, catch_again_ms: 0, catch_failures: 0, ups: 0 };
        self.lines.0.lock().unwrap().insert(id.to_owned(), line);
        let made = Secrets::load(&self.vault, id, messenger).and_then(|secrets| {
            let names = secrets.names(id).join(", ");
            let adapter = (self.options.adapter)(messenger, secrets)?;
            self.audited(audit::DAEMON, None, "secret", format!("{names} to connect {id}"), "used");
            Ok(adapter)
        });
        let (adapter, error) = match made {
            Ok(adapter) => (Some(adapter), None),
            // Until it is connected again, with tokens that work.
            Err(e) => (None, Some(e.to_string())),
        };
        let state = if error.is_some() { "error" } else { "connecting" };
        {
            let mut lines = self.lines.0.lock().unwrap();
            let line = lines.get_mut(id).filter(|line| Arc::ptr_eq(&line.stop, &stop))?;
            (line.adapter, line.state, line.error) = (adapter.clone(), state, error);
        }
        let listening = adapter.clone()?;
        let (service, id) = (Arc::clone(self), id.to_owned());
        thread::spawn(move || {
            let mut failures = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let sink = Taking { service: &service, connection: &id };
                let ended = listening.listen(&stop, &sink);
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let wait = match ended {
                    Ok(()) => {
                        failures = 0;
                        1_000
                    }
                    Err(error) => {
                        let (state, after) = match &error {
                            ChannelError::Refused(_) => ("error", Some(RETRY_MAX_MS)),
                            ChannelError::Later(_, after) => ("connecting", *after),
                            ChannelError::Unsure(_) => ("connecting", None),
                        };
                        service.note_line(&id, state, Some(error.to_string()));
                        failures += 1;
                        after.unwrap_or((1_000 << failures.min(9)).min(RETRY_MAX_MS))
                    }
                };
                for _ in 0..wait / 100 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        });
        adapter
    }
}

/// The owners of a link, who all may write there. Only a bot can be stopped.
fn owners_among(allow: &[String], owners: Vec<String>, reader: &Reader) -> Result<Vec<String>, ServiceError> {
    if let Some(other) = owners.iter().find(|id| !allow.contains(id)) {
        return Err(ServiceError::new("invalid", format!("{other} is not among those who may write there")));
    }
    if !owners.is_empty() && matches!(reader, Reader::Room(_)) {
        return Err(ServiceError::new("invalid", "a room has no owner to stop it for; name owners where a bot reads"));
    }
    Ok(owners)
}

pub(super) fn for_the_person(out: &Outgoing) -> bool {
    matches!(out.state, OutState::Waiting | OutState::Failed | OutState::Unsure)
}

impl Reader {
    /// Whether what is written there reaches this bot.
    pub(super) fn is(&self, store: &Store, bot: &str) -> bool {
        match self {
            Reader::Bot(reader) => reader == bot,
            Reader::Room(room) => store.rooms.get(room).is_ok_and(|room| room.has(bot)),
        }
    }
}

/// Why a text should not go out unseen.
fn secret(text: &str) -> Option<String> {
    let mut found = guard::scan(text);
    found.retain(|f| f.risk == Risk::Secret);
    (!found.is_empty()).then(|| format!("it may have a secret in it: {}", guard::describe(&found)))
}

/// Whether a link reads a message at all: every one, or with `mention_only`
/// what is to the app alone, mentions it, or goes on in a thread it reads.
fn addressed(link: &Link, received: &[Received], message: &Incoming) -> bool {
    let goes_on = message.place.thread.is_some() && received.iter().any(|r| r.link == link.name && r.reply_to == message.reply_to);
    !link.mention_only || message.direct || message.mentions_us || goes_on
}

/// So many seconds in words: `90 minutes`, `1 hour`, `2 days`.
fn span(seconds: u64) -> String {
    let (n, unit) = match seconds {
        s if s >= 172_800 && s % 86_400 == 0 => (s / 86_400, "day"),
        s if s >= 3_600 && s % 3_600 == 0 => (s / 3_600, "hour"),
        s if s >= 60 => (s / 60, "minute"),
        s => (s, "second"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// What the bot reads: who wrote, through which messenger, in which link
/// and where there, as JSON, so that the message cannot pass for the text
/// around it. `[inbound]` marks it as written outside, also from an owner
/// of the link, who is named as one and nothing more.
fn frame(messenger: &str, link: &Link, message: &Incoming, notes: &[String]) -> String {
    let owner = link.owners.contains(&message.from);
    let mut block = json!({
        "from": message.from, "messenger": messenger, "channel": link.name, "place": message.reply_to, "text": message.text,
    });
    if owner {
        block["owner"] = json!(true);
    }
    if !notes.is_empty() {
        block["files_not_taken"] = json!(notes);
    }
    situation::guest(messenger, &json!(link.name).to_string(), &situation::block(&block), owner)
}

/// What somebody wrote, out of what the bot read of it (see `frame`).
pub(super) fn said_outside(framed: &str) -> Option<String> {
    let block = framed.split_once("```json\n")?.1.split_once("\n```")?.0;
    serde_json::from_str::<Value>(block).ok()?["text"].as_str().map(str::to_owned)
}
