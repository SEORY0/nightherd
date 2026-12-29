//! What a chat needs to show a conversation while it happens: the timeline
//! (see `timeline`), the events that follow it (see `events`), how each turn
//! ended, and what the person has seen.
//!
//! The store stays what routines, channels and other bots read. Everything
//! here is for the person: none of it is taken at the endpoint of a bot's
//! session.

use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use super::{Params, Reply, Service, ServiceError, USER};
use crate::config::Driver;
use crate::events::MAX_WAIT;
use crate::registry;
use crate::store::Kind as MessageKind;
use crate::time;
use crate::timeline::{
    self, CONTINUES, Entry, Kind, MAX_TOOL_INPUT_BYTES, MAX_TOOL_OUTPUT_BYTES, NewEntry, bot_conv,
    clip, clip_value, room_conv,
};
use crate::tools::catalog;

const DEFAULT_ENTRIES: usize = 100;
/// More than this is never read into one answer.
const MAX_ENTRIES: usize = 1000;
/// While somebody followed the events this lately, the daemon looks closer at
/// what bots in terminals say of their work.
pub(super) const LISTENING: Duration = Duration::from_secs(45);

/// How a turn ended, as its entry in the timeline says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    Completed,
    /// The person stopped it, or the bot itself with `stop_all`.
    InterruptedByUser,
    /// It was stopped for a message of the person, which began the next turn.
    Redirected,
    Failed,
    /// Its program ended, or the daemon did, while it was under way.
    Disconnected,
}

impl Ending {
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::InterruptedByUser => "interrupted_by_user",
            Self::Redirected => "redirected",
            Self::Failed => "failed",
            Self::Disconnected => "disconnected",
        }
    }

    /// Whether the person can ask to go on with it. Never with what they stopped.
    fn continues(self) -> bool {
        matches!(self, Self::Failed | Self::Disconnected)
    }
}

#[derive(Default)]
pub(super) struct Chat {
    /// What was last said of each bot's status, so that it is said once.
    statuses: Mutex<HashMap<String, Value>>,
}

impl Service {
    pub(super) fn at(&self) -> String {
        time::rfc3339(self.now())
    }

    /// Tells whoever follows the bot's conversation that something happened.
    pub(super) fn tell(&self, bot: &str, kind: &str, fields: Value) {
        self.events.emit(&bot_conv(bot), kind, &self.at(), fields);
    }

    /// Adds an entry to the bot's timeline. Not being able to costs the chat a
    /// line, and never the work that it is about.
    pub(super) fn chat_add(&self, bot: &str, new: NewEntry) -> Option<Entry> {
        let added = self.timeline.append(&bot_conv(bot), new, &self.at());
        added
            .inspect_err(|e| eprintln!("nightherd-botd: cannot add to the timeline of {bot}: {e}"))
            .ok()
    }

    /// The same for any conversation: a bot's own, or a room's.
    pub(super) fn chat_add_to(&self, conv: &str, new: NewEntry) -> Option<Entry> {
        let added = self.timeline.append(conv, new, &self.at());
        added
            .inspect_err(|e| eprintln!("nightherd-botd: cannot add to the timeline of {conv}: {e}"))
            .ok()
    }

    /// Changes an entry of the bot's timeline.
    pub(super) fn chat_update(&self, bot: &str, id: &str, patch: Value) {
        if let Err(e) = self.timeline.update(&bot_conv(bot), id, patch, &self.at()) {
            eprintln!("nightherd-botd: cannot change the timeline of {bot}: {e}");
        }
    }

    /// Says what the bot is at, if that is not what was said last. `status` is
    /// an object with `status` and what else is known: `source`, `detail`,
    /// `kind`, `title`, `msg`, `progress`.
    pub(super) fn status_changed(&self, bot: &str, status: Value) {
        {
            let mut statuses = self.chat.statuses.lock().unwrap();
            if statuses.get(bot) == Some(&status) {
                return;
            }
            statuses.insert(bot.to_owned(), status.clone());
        }
        self.tell(bot, "status", status);
    }

    /// A turn of the bot began.
    pub(super) fn turn_starts(&self, bot: &str, turn: &str) {
        self.tell(bot, "turn_started", json!({ "turn": turn }));
    }

    /// A turn of the bot is over: how is an entry of its timeline, for good.
    pub(super) fn turn_over(&self, bot: &str, turn: &str, ending: Ending, error: Option<&str>) {
        let mut body = json!({ "type": "turn", "outcome": ending.word() });
        if let Some(error) = error.filter(|error| !error.is_empty()) {
            body["error"] = json!(clip(error, MAX_TOOL_OUTPUT_BYTES).0);
        }
        let new = NewEntry {
            id: None,
            author: "system".into(),
            kind: Kind::System,
            turn: Some(turn.to_owned()),
            reply_to: None,
            body,
        };
        let entry = self.chat_add(bot, new);
        let fields = json!({
            "turn": turn, "outcome": ending.word(), "error": error,
            "entry": entry.map(|entry| entry.id),
        });
        self.tell(bot, "turn_ended", fields);
    }

    /// A message of the person went into work that was under way: `steered`
    /// when the harness took it in, `redirected` when the work was stopped for it.
    pub(super) fn steered(&self, bot: &str, message_id: &str, how: &str) {
        let id = timeline::message_entry(message_id);
        self.chat_update(bot, &id, json!({ "steered": how }));
    }

    /// The entry of a tool that a bot uses, or used. `output` is there once it is over.
    pub(super) fn tool_body(name: &str, input: &Value, done: Option<(bool, &str, u64)>) -> Value {
        let (input, cut) = clip_value(input, MAX_TOOL_INPUT_BYTES);
        let mut body = json!({ "name": name, "status": "running", "input": input });
        if cut {
            body["input_clipped"] = json!(true);
        }
        if let (Some(done), Some(body)) = (done, body.as_object_mut()) {
            body.extend(Self::tool_done(done.0, done.1, done.2));
        }
        body
    }

    /// What changes about a tool's entry when the tool is over.
    pub(super) fn tool_done(ok: bool, output: &str, duration_ms: u64) -> Map<String, Value> {
        let (output, cut) = clip(output, MAX_TOOL_OUTPUT_BYTES);
        let status = if ok { "done" } else { "failed" };
        let mut done = Map::new();
        done.insert("status".into(), json!(status));
        done.insert("duration_ms".into(), json!(duration_ms));
        done.insert("output".into(), json!(output));
        if cut {
            done.insert("output_clipped".into(), json!(true));
        }
        done
    }

    // What the person asks for

    /// The conversation a request names, if there is such a bot or room.
    pub(super) fn conv(&self, params: &Params) -> Result<String, ServiceError> {
        let conv = params.text("conv")?;
        match conv.split_once(':') {
            Some(("bot", id)) => drop(registry::load(&self.home, id)?),
            Some(("room", id)) => drop(self.store().rooms.get(id)?),
            _ => {
                let error = format!("no conversation {conv:?}: it is bot:<id> or room:<id>");
                return Err(ServiceError::new("invalid", error));
            }
        }
        Ok(conv)
    }

    /// Every conversation there is.
    pub(super) fn convs(&self) -> Vec<String> {
        let bots = registry::list(&self.home).map(|(bots, _)| bots);
        let mut convs: Vec<String> = bots.unwrap_or_default().iter().map(|bot| bot_conv(&bot.id)).collect();
        convs.extend(self.store().rooms.list().map(|room| room_conv(&room.id)));
        convs
    }

    /// Waits for what happens next, in one conversation or in all of them.
    /// The store is not held meanwhile, and other requests go on.
    pub(super) fn events_since(&self, params: Params) -> Reply {
        params.only(&["cursor", "conv", "wait_ms"])?;
        let cursor = params.optional::<String>("cursor")?;
        let conv = params.optional::<String>("conv")?;
        if let Some(conv) = &conv
            && !conv.starts_with("bot:")
            && !conv.starts_with("room:")
        {
            let error = format!("no conversation {conv:?}: it is bot:<id> or room:<id>");
            return Err(ServiceError::new("invalid", error));
        }
        let wait = params.optional::<u64>("wait_ms")?;
        let wait = wait.map_or(MAX_WAIT, Duration::from_millis);
        // A command that stands in for the daemon ends with its answer: nothing
        // happens in it that could be waited for.
        let wait = if self.options.sessions { wait } else { Duration::ZERO };
        let batch = self.events.since(cursor.as_deref(), conv.as_deref(), wait, || self.pump());
        Ok(json!({ "cursor": batch.cursor, "events": batch.events, "reset": batch.reset }))
    }

    /// A page of a conversation, with where to follow it from and what it is
    /// at right now, so that a chat opened in the middle of a turn shows it.
    pub(super) fn timeline_list(&self, params: Params) -> Reply {
        params.only(&["conv", "limit", "before"])?;
        let conv = self.conv(&params)?;
        let limit = params.optional("limit")?.unwrap_or(DEFAULT_ENTRIES).min(MAX_ENTRIES);
        let before = params.optional::<u64>("before")?;
        // First: what is read after it may be in the events once more, never missing from both.
        let (cursor, mut live) = self.events.snapshot(&conv);
        let all = self.timeline.entries(&conv)?;
        let goes_on = continuable(&all, live["turn"].as_str()).map(|turn| json!({ "turn": turn.id, "outcome": turn.body["outcome"] }));
        let mut entries: Vec<Entry> = all.into_iter().filter(|entry| before.is_none_or(|before| entry.seq < before)).collect();
        let more = entries.len() > limit;
        entries.drain(..entries.len().saturating_sub(limit));
        if let Some(bot) = conv.strip_prefix("bot:") {
            // Nobody waits for an answer that the turn or the daemon did not outlive.
            let waiting = self.approval_ids(bot);
            for entry in &mut entries {
                let pending = entry.kind == Kind::Approval && entry.body["state"] == "pending";
                if pending && !waiting.contains(&entry.id) {
                    entry.body["state"] = json!("expired");
                }
            }
            // A text that is an entry by now is no longer being written.
            let turn = live["turn"].clone();
            if let Some(parts) = live["parts"].as_array_mut() {
                let written = |part: &Value| {
                    let same = |entry: &Entry| entry.body["part"] == part["part"] && json!(entry.turn) == turn;
                    entries.iter().any(same)
                };
                parts.retain(|part| !written(part));
            }
            if live["status"].is_null() {
                live["status"] = self.status_now(bot);
            }
        }
        let (seen, last) = self.timeline.marks(std::slice::from_ref(&conv));
        Ok(json!({
            "conv": conv, "entries": entries, "more": more, "cursor": cursor, "live": live,
            "seen": seen.get(&conv).copied().unwrap_or_default(), "last": last.get(&conv).copied().unwrap_or_default(),
            "continue": goes_on,
        }))
    }

    /// What is known of the bot's status without an event that said it.
    fn status_now(&self, bot: &str) -> Value {
        let Ok(config) = registry::load(&self.home, bot) else {
            return Value::Null;
        };
        let session = self.session_json(&config);
        if !session.is_null() {
            return json!({ "status": session["status"], "source": "reported" });
        }
        let terminal = self.terminal_seen(&config);
        match terminal["status"].is_null() {
            true => Value::Null,
            false => json!({ "status": terminal["status"], "source": terminal["source"] }),
        }
    }

    /// With `conv`: the person has seen it up to `seq`, or to its end. Always
    /// answers with the marks of all conversations, which every client shares.
    pub(super) fn timeline_seen(&self, params: Params) -> Reply {
        params.only(&["conv", "seq", "caller"])?;
        if params.has("conv") {
            self.person_only(&params)?;
            let conv = self.conv(&params)?;
            self.timeline.see(&conv, params.optional("seq")?, &self.at())?;
        }
        let (seen, last) = self.timeline.marks(&self.convs());
        Ok(json!({ "seen": seen, "last": last }))
    }

    /// The person asks the bot to go on with a turn that failed or was cut
    /// off. Not with one they stopped: that was their word.
    pub(super) fn turn_continue(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        self.person_only(&params)?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        let entries = self.timeline.entries(&bot_conv(&bot))?;
        let Some(turn) = continuable(&entries, self.active_turn(&bot).as_deref()) else {
            let error = format!("{bot} has no turn to go on with: only one that failed or was cut off can be continued, and only until something else is said");
            return Err(ServiceError::new("not_found", error));
        };
        let why = match turn.body["error"].as_str() {
            Some(error) => format!(" ({error})"),
            None => String::new(),
        };
        let text = format!("[nightherd] Your last turn ended before it was done{why}. Carry on from where it stopped.");
        let mut asked = Map::new();
        asked.insert("bot".into(), json!(bot));
        asked.insert("text".into(), json!(text));
        // Asked twice, it is one message.
        asked.insert("client_id".into(), json!(format!("{CONTINUES}{}-{}", turn.seq, turn.turn.as_deref().unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric()).take(40).collect::<String>())));
        asked.insert("deliver".into(), json!(true));
        let mut sent = self.enqueue(&Params::own(&asked), "bot", MessageKind::Message, USER.into(), None)?;
        self.chat_update(&bot, &turn.id, json!({ "continued": true }));
        sent["turn"] = json!(turn.id);
        Ok(sent)
    }

    /// A bot in a terminal used one of the daemon's tools: its `mcp` or `tool`
    /// command says so, since nothing else would show it. What a session uses
    /// its harness reports itself, and what the person runs for a bot is not
    /// what the bot did.
    pub(super) fn tool_note(&self, params: Params) -> Reply {
        params.only(&["bot", "tool", "args", "ok", "output", "ms", "caller"])?;
        let bot = params.text("bot")?;
        let config = registry::load(&self.home, &bot)?;
        let tool = params.text("tool")?;
        let own = self.owner(&params)?.is_some_and(|(_, owner)| owner == bot);
        let ok = params.optional("ok")?.unwrap_or(true);
        // What a `say`, an `attach`, a `card` or a `react` that worked did is in the chat already.
        let shows_itself = tool == catalog::REPLY || (ok && catalog::SHOWS_ITSELF.contains(&tool.as_str()));
        if !own || config.driver.is_some_and(Driver::structured) || catalog::find(&tool).is_none() || shows_itself {
            return Ok(json!({ "bot": bot, "noted": false }));
        }
        let args = params.optional::<Value>("args")?.unwrap_or(Value::Null);
        let output = params.optional::<String>("output")?.unwrap_or_default();
        let ms = params.optional("ms")?.unwrap_or(0);
        let mut body = Self::tool_body(&tool, &args, Some((ok, &output, ms)));
        body["via"] = json!("daemon");
        let new = NewEntry {
            id: None,
            author: bot_conv(&bot),
            kind: Kind::Tool,
            turn: self.terminal_turn(&bot),
            reply_to: None,
            body,
        };
        let noted = self.chat_add(&bot, new).is_some();
        Ok(json!({ "bot": bot, "noted": noted }))
    }
}

/// The turn that the person can ask to go on with: the last one, if it failed
/// or was cut off, was not continued yet, and nothing was said since: not by
/// the person, and not by the bot in a turn after it, which `under_way` may
/// be without an entry yet.
fn continuable<'a>(entries: &'a [Entry], under_way: Option<&str>) -> Option<&'a Entry> {
    let is_turn = |entry: &Entry| entry.kind == Kind::System && entry.body["type"] == "turn";
    let place = entries.iter().rposition(is_turn)?;
    let turn = &entries[place];
    let ending = turn.body["outcome"].as_str()?;
    let all = [Ending::Completed, Ending::InterruptedByUser, Ending::Redirected, Ending::Failed, Ending::Disconnected];
    let goes_on = all.iter().any(|known| known.word() == ending && known.continues());
    let later = |entry: &Entry| {
        // A message to the bot only waits for a turn. An answer that names no turn is not this one's.
        let waits = entry.body.get("delivery").is_some();
        let answer = entry.kind == Kind::Text && entry.author != "system" && entry.body.get("to").is_none();
        entry.author == USER || (entry.turn != turn.turn && !waits && (entry.turn.is_some() || answer))
    };
    let moved_on = entries[place + 1..].iter().any(later) || under_way.is_some_and(|now| turn.turn.as_deref() != Some(now));
    (goes_on && turn.body["continued"] != true && !moved_on).then_some(turn)
}
