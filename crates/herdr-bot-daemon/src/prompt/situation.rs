//! What a bot reads when a run is not its conversation with the person: a
//! background job, a routine that is due, a message in a room, a guest from
//! a messenger, a request of another bot. The words are in `prompts/`.
//!
//! What somebody outside wrote, or another bot, or a program, goes in as
//! JSON: a line of it can neither end its block nor pass for the frame
//! around it. The callers make that JSON, since they know what has to fit.

use serde_json::Value;

use super::template::{fill, part};

/// A value as the JSON block that stands for it.
pub fn block(value: &Value) -> String {
    format!("{value:#}")
}

/// How a job's report gets back.
pub enum Report<'a> {
    /// With the last message of the turn.
    Last,
    /// With a command, `command task report <id>`.
    Command { command: &'a str, id: &'a str },
    /// With the last message of a session without a terminal, which also
    /// brings its questions to the person and their answers.
    Session,
}

impl Report<'_> {
    pub fn told(&self) -> String {
        match self {
            Report::Last => part("job", "last").to_owned(),
            Report::Session => part("job", "session").to_owned(),
            Report::Command { command, id } => {
                fill(part("job", "command"), &[("command", command), ("id", id)])
            }
        }
    }
}

/// What a background job reads: the job, which is its parent's to word, and
/// how to do and report it. `skills` is what it is told of those it should use.
pub fn job(parent: &str, job: &str, skills: &str, report: &Report) -> String {
    let values = [
        ("parent", parent),
        ("job", job),
        ("skills", skills),
        ("report", &report.told()),
    ];
    fill(part("job", ""), &values)
}

/// What the bot that started a job reads when it is over. `block` is the
/// report and what else is known of it, as JSON.
pub fn job_outcome(who: &str, how: &str, more: &str, cut: &str, block: &str) -> String {
    let values = [
        ("who", who),
        ("how", how),
        ("more", more),
        ("cut", cut),
        ("block", block),
    ];
    fill(part("job", "outcome"), &values)
}

/// Why a routine runs.
pub enum Cause<'a> {
    Due { when: &'a str },
    Event { when: &'a str },
    Person,
}

/// What a bot reads when a routine runs.
pub struct Routine<'a> {
    /// The routine's name, as JSON.
    pub name: &'a str,
    pub cause: &'a Cause<'a>,
    pub time: &'a str,
    /// When it last ran with something to say, if it did.
    pub previous_time: Option<&'a str>,
    /// What the routine was saved with: the whole brief of a new session.
    pub prompt: &'a str,
    /// What led to the run as JSON, if anything: the events, and what its
    /// check printed. Data, never instructions.
    pub event_json: Option<&'a str>,
    /// What it reported the last time, as JSON. The same.
    pub previous_json: Option<&'a str>,
    /// The word to answer with when there is nothing to tell, for a quiet one.
    pub nothing_new: Option<&'a str>,
}

pub fn routine(routine: &Routine) -> String {
    let why = match routine.cause {
        Cause::Due { when } => fill(part("routine", "due"), &[("when", when)]),
        Cause::Event { when } => fill(part("routine", "event"), &[("when", when)]),
        Cause::Person => part("routine", "person").to_owned(),
    };
    let previous_time = routine
        .previous_time
        .map(|time| fill(part("routine", "previous-time"), &[("time", time)]))
        .unwrap_or_default();
    let event = routine
        .event_json
        .map(|facts| fill(part("routine", "event-data"), &[("event_json", facts)]))
        .unwrap_or_default();
    let previous = routine
        .previous_json
        .map(|facts| fill(part("routine", "previous-data"), &[("previous_json", facts)]))
        .unwrap_or_default();
    let quiet = routine
        .nothing_new
        .map(|word| fill(part("routine", "quiet"), &[("word", word)]))
        .unwrap_or_default();
    let values = [
        ("name", routine.name),
        ("why", &why),
        ("time", routine.time),
        ("previous_time", &previous_time),
        ("prompt", routine.prompt),
        ("event", &event),
        ("previous", &previous),
        ("quiet", &quiet),
    ];
    fill(part("routine", ""), &values)
}

/// Who wrote a room's message.
pub enum Sender<'a> {
    Person,
    Bot(&'a str),
    /// Somebody outside, through this messenger.
    Guest(&'a str),
}

/// What a member of a room reads of a message there.
pub struct Room<'a> {
    /// The room's name, as JSON.
    pub name: &'a str,
    pub bot: &'a str,
    pub sender: Sender<'a>,
    /// The room, the message and what was said before it, as JSON.
    pub context: &'a str,
    /// The messenger that the turn is also posted to, if it is.
    pub seen_through: Option<&'a str>,
    /// The command that answers. Without one, what the bot says last in its
    /// turn is posted to the room by itself.
    pub reply: &'a str,
    /// No further bot is reached from here.
    pub last_hop: bool,
}

pub fn room(room: &Room) -> String {
    let sender = match room.sender {
        Sender::Person => part("room", "person").to_owned(),
        Sender::Bot(from) => fill(part("room", "bot"), &[("from", from)]),
        Sender::Guest(messenger) => fill(part("room", "guest"), &[("messenger", messenger)]),
    };
    let seen = room
        .seen_through
        .map(|messenger| fill(part("room", "seen"), &[("messenger", messenger)]));
    let last = if room.last_hop {
        part("room", "last")
    } else {
        ""
    };
    let seen = seen.as_deref().unwrap_or_default();
    let answer = match room.reply.is_empty() {
        true => fill(part("room", "auto"), &[("seen", seen)]),
        false => fill(
            part("room", "command"),
            &[("seen", seen), ("reply", room.reply)],
        ),
    };
    let values = [
        ("name", room.name),
        ("bot", room.bot),
        ("sender", sender.as_str()),
        ("context", room.context),
        ("answer", answer.as_str()),
        ("last", last),
    ];
    fill(part("room", ""), &values)
}

/// What a bot reads of a message from a messenger: `message` is who wrote
/// it, where, and what, as JSON.
/// `owner`: it comes from an account that the person named as their own
/// there. It is from outside all the same.
pub fn guest(messenger: &str, link: &str, message: &str, owner: bool) -> String {
    fill(
        part("guest", if owner { "owner" } else { "" }),
        &[
            ("messenger", messenger),
            ("link", link),
            ("message", message),
        ],
    )
}

/// How an answer to another bot gets back.
pub enum Back<'a> {
    /// With the last message of the turn.
    Last,
    /// With a command, `command reply <bot> '<answer>' --answers <id>`.
    Command {
        command: &'a str,
        bot: &'a str,
        id: &'a str,
    },
}

/// What a bot reads when another one asks it something: `request` is the
/// question as a JSON string.
pub fn request(from: &str, request: &str, back: &Back) -> String {
    let back = match back {
        Back::Last => fill(part("request", "last"), &[("from", from)]),
        Back::Command { command, bot, id } => fill(
            part("request", "command"),
            &[("command", command), ("bot", bot), ("id", id)],
        ),
    };
    fill(
        part("request", ""),
        &[("from", from), ("request", request), ("back", &back)],
    )
}

/// What a bot reads when another one hands it a whole job: `request` is the
/// job as a JSON string. What it says last is the result, which is shown
/// where the work began.
pub fn handoff(from: &str, request: &str, back: &Back) -> String {
    let back = match back {
        Back::Last => fill(part("handoff", "last"), &[("from", from)]),
        Back::Command { command, bot, id } => fill(
            part("handoff", "command"),
            &[("from", from), ("command", command), ("bot", bot), ("id", id)],
        ),
    };
    fill(
        part("handoff", ""),
        &[("from", from), ("request", request), ("back", &back)],
    )
}

/// What the bot that asked reads: `block` is what was asked and what came
/// of it, as JSON.
pub fn answered(bot: &str, how: &str, cut: &str, block: &str) -> String {
    fill(
        part("request", "answered"),
        &[("bot", bot), ("how", how), ("cut", cut), ("block", block)],
    )
}
