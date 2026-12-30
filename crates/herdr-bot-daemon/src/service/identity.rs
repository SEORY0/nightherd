//! Who asks. The person may do everything; a bot or a subagent only what is
//! its own, and never what is the person's to decide.
//!
//! What a request says of itself does not make it the person's. In order:
//!
//! 1. A request at the endpoint of a bot's session is that bot's, and only
//!    for the operations a bot needs. Whom it names as acting is replaced by
//!    the bot.
//! 2. At the control endpoint the system says which process asks. One that
//!    descends from the process of a session is that session's bot; one that
//!    descends from the terminal of a bot or a subagent is that one, where
//!    herdr-core tells the terminal's process.
//! 3. Otherwise the `caller` of the request counts as before: the terminal it
//!    was sent from, or the session. It can make a caller a bot, never the
//!    person.
//!
//! All of this runs as one user of the system. A bot's process that cuts
//! itself loose from what started it, or that writes to the files of the home
//! directly, is not held back by any of it: see `peer`.

use serde_json::json;
use std::borrow::Cow;

use super::{Params, Reply, SESSION_CALLER, Service, ServiceError, USER};
use crate::core::{BOT_LABEL, TASK_LABEL};
use crate::ipc::{Peer, Request};

/// What a bot may ask at the endpoint of its session, and the parameter that
/// says who acts there: it is always the bot. Everything else is the person's,
/// or the daemon's own.
const BOT_OPS: [(&str, Option<&str>); 68] = [
    ("ping", None),
    ("whoami", None),
    // What it answered.
    ("bot.reply", Some("bot")),
    // The tools of `tools::catalog`.
    ("task.start", Some("bot")),
    ("task.list", Some("bot")),
    ("task.show", None),
    ("task.stop", None),
    // That it used one of them, for the person's chat. Never the chat itself:
    // timelines and events are the person's, and not taken here.
    ("tool.note", Some("bot")),
    // `attach` and `say`: into its own chat. The store of blobs is the person's.
    ("chat.attach", Some("bot")),
    ("chat.say", Some("bot")),
    // `card` and `react`: the same. Editing, deleting and the person's own
    // reactions are the person's.
    ("chat.card", Some("bot")),
    ("chat.react", Some("bot")),
    // `stop_all`: its own work, and nobody else's.
    ("bot.stop", Some("bot")),
    ("bot.list", None),
    ("dm", Some("from")),
    ("choice.ask", Some("bot")),
    // `create_routine`, `change_routine` and `list_routines`: its own, and
    // only in a turn that the person began (see `service::routines`).
    ("routine.create", Some("bot")),
    ("routine.propose", Some("bot")),
    ("routine.change", None),
    ("routine.list", Some("bot")),
    ("trigger.list", Some("bot")),
    ("memory.propose", Some("bot")),
    // `remember`, `correct`, `forget`, `recall` and `search_past`: the shared facts and its
    // own notes, by what its turn allows (see `service::memory`). Accepting
    // a fact that waits is the person's.
    ("know.save", Some("bot")),
    ("know.correct", Some("bot")),
    ("know.forget", Some("bot")),
    ("know.history", Some("bot")),
    ("know.list", Some("bot")),
    // What it may find is narrowed down to what is its own (see `service::search`).
    ("search", Some("bot")),
    ("summary.list", Some("bot")),
    ("channel.links", Some("bot")),
    ("channel.send", Some("bot")),
    ("skill.show", Some("bot")),
    ("skill.propose", Some("bot")),
    // `draft`: it prepares, and sees what it prepared. Sending is the person's.
    ("draft.create", Some("bot")),
    ("draft.list", Some("bot")),
    ("draft.show", None),
    // The tools of the apps that the person connected and turned on for it,
    // `find_tool`, `use_tool` and `connect_app` (see `service::connectors`).
    // Connecting, grading and turning on are the person's.
    ("connector.offer", Some("bot")),
    ("connector.find", Some("bot")),
    ("connector.ask", Some("bot")),
    ("connector.use", Some("bot")),
    // Its browser (see `service::browser`): what a step there needs is
    // decided where it arrives. What the person does in a handover, saying
    // that they are done and closing the browser are the person's.
    ("browser.status", Some("bot")),
    ("browser.downloads", Some("bot")),
    ("browser.open", Some("bot")),
    ("browser.read", Some("bot")),
    ("browser.click", Some("bot")),
    ("browser.type", Some("bot")),
    ("browser.screenshot", Some("bot")),
    ("browser.upload", Some("bot")),
    ("browser.handover", Some("bot")),
    // What it may know of itself, and what its instructions name beside the tools.
    ("bot.show", Some("id")),
    ("bot.status", Some("id")),
    ("context.show", Some("bot")),
    // Also another bot's: an answer that was cut is read in full there.
    ("history.list", None),
    ("soul.show", Some("bot")),
    ("memory.show", Some("bot")),
    ("skill.list", Some("bot")),
    ("library.list", None),
    ("library.show", None),
    ("harness.list", None),
    ("routine.show", None),
    ("routine.pause", None),
    ("room.list", None),
    ("room.show", None),
    ("room.history", None),
    ("room.send", Some("from")),
    // `skip_reply`: it has nothing to add to the room that its turn is of.
    ("room.skip", Some("bot")),
    // The main bot makes bots when the person agrees. What only the person
    // may set is refused there, as for a bot in a terminal.
    ("bot.create", None),
    ("core.status", None),
];

/// What a subagent may ask at the endpoint of its session (see `jobs`), and
/// the parameter that names it there. It has its report, a question to the
/// person through its bot's chat, and the apps that its job was given. Every
/// other operation is its bot's or the person's: it starts nothing, writes to
/// nobody, remembers nothing, and approves nothing.
const JOB_OPS: [(&str, Option<&str>); 8] = [
    ("ping", None),
    ("whoami", None),
    ("task.report", Some("id")),
    ("task.show", Some("id")),
    ("choice.ask", Some("bot")),
    ("connector.offer", Some("bot")),
    ("connector.find", Some("bot")),
    ("connector.use", Some("bot")),
];

/// Operations in which a parameter says who acts. A bot or a subagent acts
/// only as itself; the person may act for any of them, as they always could.
const ACTS_AS: [(&str, &str); 27] = [
    ("dm", "from"),
    ("room.send", "from"),
    ("room.skip", "bot"),
    ("bot.reply", "bot"),
    ("bot.prompt", "bot"),
    ("choice.ask", "bot"),
    ("memory.propose", "bot"),
    ("skill.propose", "bot"),
    ("task.report", "id"),
    ("tool.note", "bot"),
    ("chat.attach", "bot"),
    ("chat.say", "bot"),
    ("chat.card", "bot"),
    ("chat.react", "bot"),
    ("connector.offer", "bot"),
    ("connector.find", "bot"),
    ("connector.ask", "bot"),
    ("connector.use", "bot"),
    ("browser.status", "bot"),
    ("browser.downloads", "bot"),
    ("browser.open", "bot"),
    ("browser.read", "bot"),
    ("browser.click", "bot"),
    ("browser.type", "bot"),
    ("browser.screenshot", "bot"),
    ("browser.upload", "bot"),
    ("browser.handover", "bot"),
];

thread_local! {
    /// The operation this thread answers, for the record of a refusal that
    /// is made far from where the operation is named.
    static OP: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Says which operation the thread is at, until the next one.
pub(super) fn answering(op: &str) {
    OP.with_borrow_mut(|at| op.clone_into(at));
}

fn not_allowed(message: impl Into<String>) -> ServiceError {
    ServiceError::new("not_allowed", message)
}

impl Service {
    /// The request as it counts. One from a bot's session is checked against
    /// what a bot may ask, and made the bot's own.
    pub(super) fn bound<'a>(
        &self,
        request: &'a Request,
        peer: &Peer,
    ) -> Result<Cow<'a, Request>, ServiceError> {
        let (label, bot) = match peer {
            // The endpoint ends with its session; a request may still be on its way.
            Peer::Session { bot, key } => (self.session_owner(&format!("{bot}:{key}"))?.0, bot.clone()),
            // A subagent that asks at the person's door, known by its process,
            // has no more there than at its own.
            Peer::Control(Some(line)) => {
                let jobs = self.job_processes();
                match line.iter().find_map(|pid| jobs.iter().find(|(_, of)| of == pid)) {
                    Some((job, _)) => (TASK_LABEL, job.clone()),
                    None => return Ok(Cow::Borrowed(request)),
                }
            }
            _ => return Ok(Cow::Borrowed(request)),
        };
        let bot = &bot;
        // A subagent's session has fewer operations than a bot's.
        let (ops, why): (&[(&str, Option<&str>)], &str) = match label {
            TASK_LABEL => (&JOB_OPS, "a subagent cannot do this; say in your report what else is needed"),
            _ => (&BOT_OPS, "only the person can do this, not a bot; ask them"),
        };
        let Some((_, acting)) = ops.iter().find(|(op, _)| *op == request.op) else {
            self.refused((label, bot), &request.op, why);
            return Err(not_allowed(why));
        };
        let mut request = request.clone();
        // It is the endpoint that says who asks.
        request.params.remove("caller");
        if let Some(acting) = acting {
            request.params.insert((*acting).into(), json!(bot));
        }
        Ok(Cow::Owned(request))
    }

    /// The bot or subagent that asks; nobody for the person.
    pub(super) fn owner(
        &self,
        params: &Params,
    ) -> Result<Option<(&'static str, String)>, ServiceError> {
        match params.1 {
            // A bot's session, or that of a subagent, under its job's id.
            Peer::Session { bot, .. } if self.job(bot).is_some() => return Ok(Some((TASK_LABEL, bot.clone()))),
            Peer::Session { bot, .. } => return Ok(Some((BOT_LABEL, bot.clone()))),
            Peer::Control(Some(line)) if line.is_empty() => {
                return Err(not_allowed(
                    "the program that asked ended before anybody could tell whose it is; ask again",
                ));
            }
            Peer::Control(Some(line)) => {
                if let Some(owner) = self.owner_of_process(line) {
                    return Ok(Some(owner));
                }
            }
            Peer::Control(None) | Peer::Local => {}
        }
        self.owner_by_caller(params)
    }

    /// Whose process one of `line` is: a session's, or the terminal's of a bot
    /// or a subagent.
    fn owner_of_process(&self, line: &[u32]) -> Option<(&'static str, String)> {
        let sessions = self.session_processes();
        let session = line
            .iter()
            .find_map(|pid| sessions.iter().find(|(_, of)| of == pid));
        if let Some((bot, _)) = session {
            return Some((BOT_LABEL, bot.clone()));
        }
        // The session of a subagent: what descends from it is the subagent's.
        let jobs = self.job_processes();
        if let Some((job, _)) = line.iter().find_map(|pid| jobs.iter().find(|(_, of)| of == pid)) {
            return Some((TASK_LABEL, job.clone()));
        }
        // Without core there are no terminals to descend from.
        let terminals = self.core.processes().unwrap_or_default();
        line.iter().find_map(|pid| {
            let (_, labels) = terminals.iter().find(|(of, _)| of == pid)?;
            [TASK_LABEL, BOT_LABEL]
                .into_iter()
                .find_map(|label| Some((label, labels.get(label)?.clone())))
        })
    }

    /// By what the request says of itself: the terminal it was sent from, or
    /// one that this was started from; or the session.
    fn owner_by_caller(
        &self,
        params: &Params,
    ) -> Result<Option<(&'static str, String)>, ServiceError> {
        let Some(mut address) = params.optional::<String>("caller")? else {
            return Ok(None);
        };
        // A bot without a terminal: what runs in its session says so.
        if let Some(session) = address.strip_prefix(SESSION_CALLER) {
            return self.session_owner(session).map(Some);
        }
        for _ in 0..16 {
            let Some(terminal) = self.core.get(&address)? else {
                break;
            };
            for label in [TASK_LABEL, BOT_LABEL] {
                if let Some(id) = terminal.labels.get(label) {
                    return Ok(Some((label, id.clone())));
                }
            }
            let Some(parent) = terminal.parent else { break };
            address = parent;
        }
        Ok(None)
    }

    /// Before an operation: a bot or a subagent speaks and reports as itself,
    /// not as another one and not as the person.
    pub(super) fn acts_as_itself(&self, op: &str, params: &Params) -> Result<(), ServiceError> {
        let named = ACTS_AS.iter().find(|(known, _)| *known == op);
        if named.is_none() && op != "message.send" {
            return Ok(());
        }
        let Some((label, own)) = self.owner(params)? else {
            return Ok(());
        };
        let why = match named {
            // What the person writes to a bot is theirs alone.
            None => {
                format!("{own} cannot write as the person; a bot writes to another one with dm")
            }
            Some((_, name)) => {
                let acting = params.optional::<String>(name)?;
                // A room takes a message without a sender for the person's.
                let acting = acting.unwrap_or_else(|| USER.into());
                if acting == own {
                    return Ok(());
                }
                format!("{own} can only do this as itself, not as {acting}")
            }
        };
        self.refused((label, &own), op, &why);
        Err(not_allowed(why))
    }

    /// Who the daemon takes the caller for.
    pub(super) fn whoami(&self, params: Params) -> Reply {
        params.only(&[])?;
        let owner = self.owner(&params)?;
        let who = match &owner {
            Some((TASK_LABEL, _)) => "subagent",
            Some(_) => "bot",
            None => "person",
        };
        let by = match params.1 {
            Peer::Session { .. } => "session",
            Peer::Control(Some(_)) if owner.is_some() && !params.has("caller") => "process",
            Peer::Control(Some(_)) => "process_and_caller",
            Peer::Control(None) | Peer::Local => "caller",
        };
        Ok(json!({ "who": who, "id": owner.map(|(_, id)| id), "by": by }))
    }

    /// Writes down that somebody asked for what is not theirs, in the audit
    /// record. Not being able to changes nothing about the refusal.
    pub(super) fn refused(&self, (label, who): (&str, &str), op: &str, why: &str) {
        eprintln!("nightherd-botd: refused {op} to {who}: {why}");
        let (actor, bot) = match label {
            TASK_LABEL => (format!("task:{who}"), None),
            _ => (format!("bot:{who}"), Some(who)),
        };
        self.audited(&actor, bot, "refused", format!("{op}: {why}"), "refused");
    }

    /// For `person_only`: the same refusal, on record.
    pub(super) fn refuse_person_only(&self, owner: &(&'static str, String)) -> ServiceError {
        let why = "only the person can do this, not a bot; ask them";
        let op = OP.with_borrow(|op| op.clone());
        let op = if op.is_empty() { "what is the person's".into() } else { op };
        self.refused((owner.0, &owner.1), &op, why);
        not_allowed(why)
    }
}
