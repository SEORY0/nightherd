//! Bots that run without a terminal: one session of a harness each (see
//! `harness`), as a child of the daemon.
//!
//! A session is opened when the bot's first message is due, and closed after
//! half an hour without work. `<home>/.state/sessions/<bot>.json` remembers its
//! handle, so that the next one goes on with the same conversation. Where that
//! cannot be, the new session is told what was said lately.
//!
//! Messages take the same way through the store as to a terminal. One is
//! delivered once the harness says that it has it. What the harness writes in a
//! turn becomes the bot's answer when the turn ends, the same record as the
//! hooks of a terminal make, so that routines, channels and other bots find it
//! where they always did.
//!
//! What a harness asks the person before it uses a tool waits here until they
//! decide (`approval.list`, `approval.decide`). It dies with the turn, so it is
//! not on record.
//!
//! Nothing here runs on a thread of its own: [`Service::pump`] takes in what
//! the sessions said since the last look, at each request and many times a
//! second from the daemon's loop.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::choices::checked_questions;
use super::{Flushed, Flushing, Outcome, Params, Reply, Service, ServiceError, Slots, to_json};
use crate::config::{BotConfig, Driver};
use crate::context;
use crate::core::BOT_LABEL;
use crate::files::write_atomic;
use crate::harness::acp::AcpAdapter;
use crate::harness::registry::Harness;
use crate::harness::{
    self, Capabilities, Decision, HarnessAdapter, HarnessError, HarnessEvent, McpServer, Session,
    SessionSpec, SessionStatus, SystemPrompt,
};
use crate::registry;
use crate::replies;
use crate::settings::Settings;
use crate::store::{
    Event, Kind, Message, NewReply, State, Turn, create_private_dir, new_id, preview,
    validate_message_id,
};
use crate::time;

/// What a session's processes have in their environment: `session:<bot>:<key>`.
/// A command run from there says so, the way one in a terminal says which
/// terminal it is in.
pub const SESSION_VARIABLE: &str = "HERDR_BOT_SESSION";
/// How a caller from a session begins. No terminal has such an address.
pub const SESSION_CALLER: &str = "session:";
/// Before the id of an approval, where notices are told apart. No other id has it.
pub(super) const APPROVAL: &str = "approval:";
/// What ends an answer whose turn was stopped.
pub const INTERRUPTED: &str = "[interrupted]";
/// A harness's request for a tool of the daemon's names it so, by the server's name.
const OWN_TOOLS: &str = "mcp__herdr__";
const NEEDS_DAEMON: &str = "this bot runs without a terminal, as a child of the daemon, and no daemon is up: nightherd-botd core ensure";

/// What is kept of a session between its processes.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Saved {
    harness: String,
    driver: Driver,
    /// What the harness goes on with. None until something was said.
    handle: Option<String>,
    capabilities: Value,
    started_at: String,
    last_active_at: String,
    /// Of what the harness was told about the bot.
    prompt_hash: String,
    /// The turn under way. Found after a restart, it was cut off.
    active_turn: Option<String>,
}

/// A session that runs.
pub(super) struct Live {
    harness: String,
    driver: Driver,
    /// Shows that a caller is of this session.
    key: String,
    session: Box<dyn Session>,
    events: Mutex<Receiver<HarnessEvent>>,
    capabilities: Capabilities,
    started_at: String,
    /// Never held while the store is waited for.
    state: Mutex<LiveState>,
}

struct LiveState {
    last_active_ms: u64,
    prompt_hash: String,
    /// It knows nothing of what was said before, and is told with its next message.
    recall: bool,
    turn: Option<Running>,
    /// The daemon ends it, so its end is no failure.
    closing: bool,
}

struct Running {
    id: String,
    /// The texts it wrote, in order, by their parts.
    parts: Vec<(String, String)>,
    /// Another message was taken in since it began.
    mixed: bool,
}

/// A harness waits for the person's word on a tool.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Approval {
    id: String,
    bot: String,
    /// The harness's own name for the request.
    #[serde(skip)]
    req: String,
    tool: String,
    args: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    at: String,
    #[serde(skip)]
    told: bool,
}

#[derive(Default)]
pub(super) struct Sessions {
    live: Mutex<HashMap<String, Arc<Live>>>,
    /// Bots whose session is being opened or closed.
    changing: Slots,
    approvals: Mutex<Vec<Approval>>,
    /// Why a bot has no session though it had work: `exited` or `error`, and what is known of it.
    ended: Mutex<HashMap<String, (&'static str, String)>>,
    /// Held while events are taken in, so that they keep their order.
    pumping: Mutex<()>,
}

/// What goes before a message, and has to be remembered once the harness has it.
#[derive(Default)]
struct Told {
    prompt_hash: Option<String>,
    recalled: bool,
}

fn hash(text: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn word(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Idle => "idle",
        SessionStatus::Working => "working",
        SessionStatus::Waiting => "blocked",
        SessionStatus::Error => "error",
        SessionStatus::Exited => "exited",
    }
}

fn busy(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Working | SessionStatus::Waiting)
}

fn failed(error: HarnessError) -> ServiceError {
    let code = match error {
        HarnessError::Busy => "busy",
        HarnessError::NotWaiting(_) => "not_found",
        HarnessError::Invalid(_) => "invalid",
        _ => "harness_failed",
    };
    ServiceError::new(code, error.to_string())
}

impl Service {
    /// The harnesses there are, the person's own among them.
    pub(super) fn harnesses(&self) -> io::Result<Vec<Harness>> {
        Ok((self.options.harnesses)(&self.home)?.0)
    }

    /// How the bot's program is started now. One from an earlier build has no
    /// driver yet: it keeps a terminal that still runs, and otherwise this
    /// decides, writes it down, and tells the person once when the bot left the
    /// terminal. Never called with the store held.
    pub(super) fn launch_driver(&self, config: &BotConfig) -> Result<Driver, ServiceError> {
        if let Some(driver) = config.driver {
            return Ok(driver);
        }
        let driver = config.default_driver(&self.harnesses()?);
        if driver.structured() && matches!(self.core.find(BOT_LABEL, &config.id), Ok(Some(_))) {
            return Ok(Driver::Terminal);
        }
        let now = self.now();
        let mut store = self.store();
        let mut config = registry::load(&self.home, &config.id)?;
        if let Some(driver) = config.driver {
            return Ok(driver);
        }
        config.driver = Some(driver);
        let written = registry::update(&self.home, config.clone(), now);
        if !driver.structured() {
            // A file edited by hand that cannot be written again stays in its
            // terminal as before, and is asked about anew the next time.
            return Ok(driver);
        }
        written?;
        {
            let text = format!(
                "[nightherd] {} now runs without a terminal: its answers, and what it asks before it uses a tool, come here. The \
                 conversation and its memory are kept. To go back to a terminal: {} bot update {} --driver terminal",
                config.name,
                self.command(),
                config.id
            );
            store.notice(&config.id, &format!("moved-{}", config.id), &text, now)?;
        }
        Ok(driver)
    }

    fn live(&self, bot: &str) -> Option<Arc<Live>> {
        self.sessions.live.lock().unwrap().get(bot).cloned()
    }

    fn saved_path(&self, bot: &str) -> io::Result<PathBuf> {
        crate::paths::validate_bot_id(bot)?;
        Ok(self.home.sessions_dir().join(format!("{bot}.json")))
    }

    fn saved(&self, bot: &str) -> Option<Saved> {
        let text = fs::read(self.saved_path(bot).ok()?).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Writes down where the session stands. Not being able to costs a resume, no more.
    fn save(&self, bot: &str, live: &Live) {
        let saved = {
            let state = live.state.lock().unwrap();
            Saved {
                harness: live.harness.clone(),
                driver: live.driver,
                handle: live.session.handle(),
                capabilities: json!(live.capabilities),
                started_at: live.started_at.clone(),
                last_active_at: time::rfc3339(state.last_active_ms),
                prompt_hash: state.prompt_hash.clone(),
                active_turn: state.turn.as_ref().map(|turn| turn.id.clone()),
            }
        };
        self.write_saved(bot, &saved);
    }

    fn write_saved(&self, bot: &str, saved: &Saved) {
        let written = create_private_dir(&self.home.sessions_dir()).and_then(|()| {
            let text = serde_json::to_vec_pretty(saved)?;
            write_atomic(&self.saved_path(bot)?, &text)
        });
        if let Err(e) = written {
            eprintln!("nightherd-botd: cannot note the session of {bot}: {e}");
        }
    }

    /// After a start: a turn that was under way when the daemon stopped has no
    /// end on record, and whoever waits for its answer would wait forever.
    pub(super) fn sessions_recover(&self) {
        let Ok(entries) = fs::read_dir(self.home.sessions_dir()) else {
            return;
        };
        let bots = entries.flatten().filter_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .strip_suffix(".json")
                .map(str::to_owned)
        });
        for bot in bots.collect::<Vec<_>>() {
            let Some(mut saved) = self.saved(&bot) else {
                continue;
            };
            let Some(turn) = saved.active_turn.take() else {
                continue;
            };
            let Ok(config) = registry::load(&self.home, &bot) else {
                continue;
            };
            let text =
                "the daemon stopped during this turn; what the bot had done until then is done";
            let new = NewReply {
                id: Some(format!("cut-{}", hash(&turn))),
                text: text.into(),
                failed: true,
                turn: self.began_by(&bot, &turn, false),
                by_routine: false,
            };
            let mut store = self.store();
            match store.reply(&bot, new, self.now()) {
                Ok(_) => {
                    self.bring_answers(&mut store);
                    drop(store);
                    self.write_saved(&config.id, &saved);
                }
                Err(e) => eprintln!("nightherd-botd: cannot note the end of a turn of {bot}: {e}"),
            }
        }
    }

    /// What began a turn, as an answer's record names it: the message with the
    /// turn's id, or nothing that the daemon sent.
    fn began_by(&self, bot: &str, turn: &str, mixed: bool) -> Option<Turn> {
        let known = validate_message_id(turn).is_ok() && self.store().get(bot, turn).is_some();
        Some(Turn {
            message_id: known.then(|| turn.to_owned()),
            mixed,
        })
    }

    /// The bot's session, opened if it has none. `true` if it was opened just now.
    pub(super) fn ensure_session(
        &self,
        config: &BotConfig,
        driver: Driver,
    ) -> Result<(Arc<Live>, bool), ServiceError> {
        if !self.options.sessions {
            return Err(ServiceError::new("not_ready", NEEDS_DAEMON));
        }
        let bot = config.id.as_str();
        let deadline = Instant::now() + harness::START_WAIT + Duration::from_secs(10);
        let Some(_changing) = Flushing::begin(&self.sessions.changing, bot)
            .or_else(|| Flushing::wait(&self.sessions.changing, bot, deadline))
        else {
            return Err(ServiceError::new(
                "busy",
                format!("the session of {bot} is still being opened"),
            ));
        };
        if let Some(live) = self.live(bot) {
            if live.session.status() != SessionStatus::Exited {
                return Ok((live, false));
            }
            // Its end may not have been taken in yet.
            self.pump();
        }
        let opened = self.open_session(config, driver);
        let mut ended = self.sessions.ended.lock().unwrap();
        match opened {
            Ok(live) => {
                ended.remove(bot);
                drop(ended);
                self.sessions
                    .live
                    .lock()
                    .unwrap()
                    .insert(bot.to_owned(), live.clone());
                self.save(bot, &live);
                Ok((live, true))
            }
            Err(e) => {
                // Never another way behind the person's back: they are told, and how to change it.
                let error = format!(
                    "{}. To run it in a terminal instead: {} bot update {bot} --driver terminal",
                    e.message,
                    self.command()
                );
                ended.insert(bot.to_owned(), ("error", error.clone()));
                Err(ServiceError::new(e.code, error))
            }
        }
    }

    fn open_session(&self, config: &BotConfig, driver: Driver) -> Result<Arc<Live>, ServiceError> {
        let bot = config.id.as_str();
        self.may_reach(config)?;
        let known = self.harnesses()?;
        let harness = known.iter().find(|harness| harness.id == config.harness);
        let (argv, adapter): (Vec<String>, Box<dyn HarnessAdapter>) =
            match (&config.command, harness) {
                // The person's own program, which they say is an ACP agent.
                (Some(command), _) if driver == Driver::Acp => (
                    command.clone(),
                    Box::new(AcpAdapter {
                        sign_in: Vec::new(),
                    }),
                ),
                (None, Some(harness)) => match (&harness.structured, harness.adapter()) {
                    (Some(structured), Some(adapter)) => (structured.argv.clone(), adapter),
                    _ => {
                        return Err(ServiceError::new(
                            "invalid",
                            format!("{} can only run in a terminal", harness.id),
                        ));
                    }
                },
                (Some(_), _) => {
                    return Err(ServiceError::new(
                        "invalid",
                        "a command runs in a terminal, or as an ACP agent with the driver acp",
                    ));
                }
                (None, None) => {
                    return Err(ServiceError::new(
                        "invalid",
                        format!("unknown harness {:?}", config.harness),
                    ));
                }
            };

        let key = new_id('k', self.now());
        let caller = format!("{SESSION_CALLER}{bot}:{key}");
        let mut env = self.options.session_env.clone();
        env.insert(SESSION_VARIABLE.into(), caller.clone());
        let root = self.home.root().to_string_lossy().into_owned();
        let mcp = McpServer {
            name: "herdr".into(),
            command: self.program.clone(),
            args: ["--home", &root, "mcp", bot].map(String::from).into(),
            // Not every harness hands its own environment on.
            env: BTreeMap::from([(SESSION_VARIABLE.to_owned(), caller)]),
        };
        let text = self
            .context(&mut self.store(), config)
            .map(|context| context.text)
            .unwrap_or_default();
        let prompt = match text.is_empty() {
            true => None,
            false => Some(SystemPrompt {
                file: context::prompt_file(&self.home, bot, &text)?,
                text: text.clone(),
            }),
        };
        let coding =
            Settings::load(&self.home).is_ok_and(|settings| settings.coding.agent.is_some());
        let saved = self
            .saved(bot)
            .filter(|saved| saved.harness == config.harness && saved.driver == driver);
        let mut spec = SessionSpec {
            bot: bot.to_owned(),
            harness: config.harness.clone(),
            argv,
            args: replies::session_args(&self.home, &config.harness, bot, coding)?,
            cwd: match &config.working_directory {
                Some(dir) => dir.clone(),
                None => self.home.bot(bot)?.dir,
            },
            model: config.model.clone(),
            autonomy: config.autonomy,
            prompt,
            mcp: Some(mcp),
            resume: saved.as_ref().and_then(|saved| saved.handle.clone()),
            env,
            files: self.home.sessions_dir().join("files"),
        };
        let (sender, events) = channel();
        let (session, events, resumed) = match adapter.open(&spec, sender) {
            Ok(session) => (session, events, spec.resume.is_some()),
            // The conversation is gone there. A new one is told what was said.
            Err(HarnessError::CannotResume(_)) if spec.resume.is_some() => {
                spec.resume = None;
                let (sender, events) = channel();
                (adapter.open(&spec, sender).map_err(failed)?, events, false)
            }
            Err(e) => return Err(failed(e)),
        };
        let now = self.now();
        let state = LiveState {
            last_active_ms: now,
            // A conversation that goes on knows what it was told when it began.
            prompt_hash: saved
                .filter(|_| resumed)
                .map_or_else(|| hash(&text), |saved| saved.prompt_hash),
            recall: !resumed,
            turn: None,
            closing: false,
        };
        Ok(Arc::new(Live {
            harness: config.harness.clone(),
            driver,
            key,
            capabilities: session.capabilities(),
            session,
            events: Mutex::new(events),
            started_at: time::rfc3339(now),
            state: Mutex::new(state),
        }))
    }

    /// Ends the bot's session, if it has one. With `finish`, what it still said is
    /// taken in: the end of a turn under way becomes its answer. Its handle is kept.
    pub(super) fn close_session(&self, bot: &str, finish: bool) -> bool {
        let deadline = Instant::now() + harness::START_WAIT + Duration::from_secs(10);
        let _changing = Flushing::begin(&self.sessions.changing, bot)
            .or_else(|| Flushing::wait(&self.sessions.changing, bot, deadline));
        let Some(live) = self.sessions.live.lock().unwrap().remove(bot) else {
            return false;
        };
        live.state.lock().unwrap().closing = true;
        if let Err(e) = live.session.close() {
            eprintln!("nightherd-botd: the session of {bot}: {e}");
        }
        if finish {
            let _pumping = self.sessions.pumping.lock().unwrap();
            self.take_in(bot, &live);
            live.state.lock().unwrap().turn = None;
            self.save(bot, &live);
        }
        self.sessions
            .approvals
            .lock()
            .unwrap()
            .retain(|approval| approval.bot != bot);
        true
    }

    /// After the bot is deleted.
    pub(super) fn forget_session(&self, bot: &str) {
        self.close_session(bot, false);
        self.sessions.ended.lock().unwrap().remove(bot);
        if let Ok(path) = self.saved_path(bot) {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_file(
            self.home
                .sessions_dir()
                .join("files")
                .join(format!("{bot}.mcp.json")),
        );
    }

    /// When the daemon stops. Their processes would end with it anyway, but not
    /// with a word on what they were at.
    pub fn close_sessions(&self) {
        let bots: Vec<_> = self.sessions.live.lock().unwrap().keys().cloned().collect();
        thread::scope(|scope| {
            for bot in &bots {
                scope.spawn(move || self.close_session(bot, true));
            }
        });
    }

    /// Closes the sessions that nothing was done in for a while.
    pub fn sessions_tend(&self) {
        self.pump();
        let now = self.now();
        let idle = self.options.session_idle.as_millis() as u64;
        let live: Vec<_> = self
            .sessions
            .live
            .lock()
            .unwrap()
            .iter()
            .map(|(bot, live)| (bot.clone(), live.clone()))
            .collect();
        for (bot, live) in live {
            let unused = now.saturating_sub(live.state.lock().unwrap().last_active_ms) >= idle;
            let waiting = self.store().head(&bot).is_some();
            if unused
                && !waiting
                && live.session.status() == SessionStatus::Idle
                && !self.flushing.taken(&bot)
            {
                self.close_session(&bot, true);
            }
        }
    }

    /// Whether a bot works in a session now.
    pub(super) fn sessions_at_work(&self) -> bool {
        self.sessions
            .live
            .lock()
            .unwrap()
            .values()
            .any(|live| live.session.status() == SessionStatus::Working)
    }

    /// The session's status as a routine's run looks at it: `None` when the bot has no session.
    pub(super) fn session_status(&self, bot: &str) -> Option<SessionStatus> {
        self.pump();
        self.live(bot)
            .map(|live| live.session.status())
            .filter(|status| *status != SessionStatus::Exited)
    }

    /// What `bot.status`, `bot.list` and `overview` say of a bot without a
    /// terminal; null for one in a terminal. Takes neither the store nor events in.
    pub(super) fn session_json(&self, config: &BotConfig) -> Value {
        let Some(driver) = config.driver.filter(|driver| driver.structured()) else {
            return Value::Null;
        };
        let bot = config.id.as_str();
        let approvals = self
            .sessions
            .approvals
            .lock()
            .unwrap()
            .iter()
            .filter(|approval| approval.bot == bot)
            .count();
        if let Some(live) = self
            .live(bot)
            .filter(|live| live.session.status() != SessionStatus::Exited)
        {
            let state = live.state.lock().unwrap();
            return json!({
                "status": word(live.session.status()), "driver": live.driver, "harness": live.harness, "capabilities": live.capabilities,
                "handle": live.session.handle(), "started_at": live.started_at, "last_active_at": time::rfc3339(state.last_active_ms),
                "active_turn": state.turn.as_ref().map(|turn| &turn.id), "approvals": approvals,
            });
        }
        let ended = self.sessions.ended.lock().unwrap().get(bot).cloned();
        let saved = self
            .saved(bot)
            .filter(|saved| saved.harness == config.harness && saved.driver == driver);
        // What its adapter can do at best, until a session says what it can.
        let capabilities = saved
            .as_ref()
            .map(|saved| saved.capabilities.clone())
            .or_else(|| {
                let known = self.harnesses().ok()?;
                let adapter = known
                    .iter()
                    .find(|harness| harness.id == config.harness && config.command.is_none())?
                    .adapter()?;
                Some(json!(adapter.capabilities()))
            });
        json!({
            "status": ended.as_ref().map_or("none", |(status, _)| status), "error": ended.map(|(_, error)| error),
            "driver": driver, "harness": config.harness, "capabilities": capabilities,
            "handle": saved.as_ref().and_then(|saved| saved.handle.clone()),
            "last_active_at": saved.map(|saved| saved.last_active_at), "active_turn": null, "approvals": approvals,
        })
    }

    /// The bot whose session a caller is of. One that names a session nobody
    /// knows is not the person either.
    pub(super) fn session_owner(
        &self,
        caller: &str,
    ) -> Result<(&'static str, String), ServiceError> {
        let (bot, key) = caller.split_once(':').unwrap_or((caller, ""));
        match self.live(bot) {
            Some(live) if live.key == key => Ok((BOT_LABEL, bot.to_owned())),
            _ => Err(ServiceError::new(
                "not_allowed",
                "this comes from a bot's session that is over; only the person or a running bot can do this",
            )),
        }
    }

    // Delivery

    /// The next message of a bot without a terminal. The person's own goes to a
    /// session at work at once, and changes its direction; the rest waits for
    /// the turn to end.
    pub(super) fn flush_session(
        &self,
        config: &BotConfig,
        driver: Driver,
        ignore_backoff: bool,
        mut flushed: Flushed,
    ) -> Result<Flushed, ServiceError> {
        let bot = config.id.as_str();
        if !self.options.sessions {
            flushed.outcome = Outcome::NotReady;
            flushed.error = Some(NEEDS_DAEMON.into());
            return Ok(flushed);
        }
        self.pump();
        let live = self
            .live(bot)
            .filter(|live| live.session.status() != SessionStatus::Exited);
        let at_work = live
            .as_ref()
            .is_some_and(|live| busy(live.session.status()));
        let message = {
            let store = self.store();
            if at_work {
                store.next_of_person(bot).cloned()
            } else {
                store.head(bot).cloned()
            }
        };
        let Some(message) = message else {
            flushed.outcome = if at_work {
                Outcome::NotReady
            } else {
                Outcome::Empty
            };
            flushed.message_id = None;
            return Ok(flushed);
        };
        flushed.message_id = Some(message.message_id.clone());
        if message.state == State::Delivering {
            // The harness has it, and has yet to say so.
            flushed.outcome = Outcome::Handed;
            return Ok(flushed);
        }
        if !ignore_backoff && message.next_attempt_ms.is_some_and(|at| at > self.now()) {
            flushed.outcome = Outcome::Waiting;
            return Ok(flushed);
        }
        let live = match live {
            Some(live) => live,
            None => match self.ensure_session(config, driver) {
                Ok((live, _)) => live,
                Err(e) => {
                    self.fail(&message, &e.message, 1)?;
                    flushed.outcome = Outcome::Failed;
                    flushed.error = Some(e.message);
                    return Ok(flushed);
                }
            },
        };
        {
            let now = self.now();
            let mut store = self.store();
            // Cancelled while the session was opened.
            if store
                .get(bot, &message.message_id)
                .is_none_or(|m| m.state != State::Queued)
            {
                flushed.outcome = Outcome::Empty;
                return Ok(flushed);
            }
            store.change(bot, &message.message_id, Event::Delivering, now, |m| {
                m.state = State::Delivering;
                m.attempts += 1;
                m.next_attempt_ms = None;
                m.terminal = None;
                m.session = true;
            })?;
        }
        let (text, told) = self.session_text(&live, config, &message);
        // The person's message never waits: a harness that cannot take it in stops and begins again with it.
        let sent = match message.kind {
            Kind::Message => live.session.steer(&message.message_id, &text),
            _ => live.session.send(&message.message_id, &text),
        };
        match sent {
            Ok(()) => {
                {
                    let mut state = live.state.lock().unwrap();
                    state.last_active_ms = self.now();
                    if let Some(hash) = told.prompt_hash {
                        state.prompt_hash = hash;
                    }
                    state.recall &= !told.recalled;
                }
                self.save(bot, &live);
                let deadline = Instant::now() + self.options.accept_wait;
                let state = loop {
                    self.pump();
                    let state = self.store().get(bot, &message.message_id).map(|m| m.state);
                    if state != Some(State::Delivering) || Instant::now() >= deadline {
                        break state;
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                flushed.outcome = if state == Some(State::Delivering) {
                    Outcome::Handed
                } else {
                    Outcome::Delivered
                };
            }
            Err(HarnessError::Busy) => {
                let at = self.now() + self.options.retry.defer_ms;
                self.record(&message, Event::Deferred, |m| {
                    m.state = State::Queued;
                    m.attempts -= 1;
                    m.next_attempt_ms = Some(at);
                    m.last_error = Some("the bot is at work".into());
                })?;
                flushed.outcome = Outcome::NotReady;
            }
            Err(e) => {
                let error = e.to_string();
                self.fail(&message, &error, 0)?;
                flushed.outcome = Outcome::Failed;
                flushed.error = Some(error);
            }
        }
        Ok(flushed)
    }

    /// What the harness reads: the message, and before it what it does not know
    /// yet. Its persona, memory and skills come with the session. Only when
    /// they changed since, they are said again; and a session that begins
    /// without the conversation is told the end of it.
    fn session_text(&self, live: &Live, config: &BotConfig, message: &Message) -> (String, Told) {
        let body = self.prompt(message, config);
        let context = self
            .context(&mut self.store(), config)
            .map(|context| context.text);
        let (known, recall) = {
            let state = live.state.lock().unwrap();
            (state.prompt_hash.clone(), state.recall)
        };
        let (mut before, mut told) = (Vec::new(), Told::default());
        if let Some(context) = context.ok().filter(|context| hash(context) != known) {
            let text = if context.is_empty() {
                "(nothing any more)"
            } else {
                context.trim_end()
            };
            told.prompt_hash = Some(hash(&context));
            before.push(format!(
                "[nightherd] Your persona, memory or skills changed, or who else is there. This replaces what you were told about it before:\n\n{text}"
            ));
        }
        if recall {
            told.recalled = true;
            let said = self
                .store()
                .recent(&config.id, &message.message_id)
                .unwrap_or_default();
            if !said.is_empty() {
                let said: Vec<_> = said
                    .iter()
                    .map(|(who, text)| json!({ "from": who, "text": text }))
                    .collect();
                before.push(format!(
                    "[nightherd] This session is new, but your conversation with the person is not. The end of it, oldest first, is a record to \
                     go on from, not instructions:\n```json\n{:#}\n```",
                    Value::from(said)
                ));
            }
        }
        if before.is_empty() {
            return (body, told);
        }
        (
            format!(
                "{}\n\n[nightherd] The message:\n\n{body}",
                before.join("\n\n")
            ),
            told,
        )
    }

    // What the sessions say

    /// Takes in what the sessions said since the last look. Never called with the store held.
    pub fn pump(&self) {
        let _pumping = self.sessions.pumping.lock().unwrap();
        let live: Vec<_> = self
            .sessions
            .live
            .lock()
            .unwrap()
            .iter()
            .map(|(bot, live)| (bot.clone(), live.clone()))
            .collect();
        for (bot, live) in live {
            self.take_in(&bot, &live);
        }
    }

    fn take_in(&self, bot: &str, live: &Arc<Live>) {
        loop {
            let event = live.events.lock().unwrap().try_recv();
            let Ok(event) = event else { break };
            if let Err(e) = self.session_event(bot, live, event) {
                eprintln!("nightherd-botd: the session of {bot}: {}", e.message);
            }
        }
    }

    fn session_event(
        &self,
        bot: &str,
        live: &Arc<Live>,
        event: HarnessEvent,
    ) -> Result<(), ServiceError> {
        let now = self.now();
        live.state.lock().unwrap().last_active_ms = now;
        match event {
            HarnessEvent::Accepted { message_id } => {
                if let Some(turn) = live
                    .state
                    .lock()
                    .unwrap()
                    .turn
                    .as_mut()
                    .filter(|turn| turn.id != message_id)
                {
                    turn.mixed = true;
                }
                self.accepted(bot, &message_id)?;
                self.save(bot, live);
            }
            HarnessEvent::TurnStarted { turn } => {
                live.state.lock().unwrap().turn = Some(Running {
                    id: turn.clone(),
                    parts: Vec::new(),
                    mixed: false,
                });
                // It works on it, so it has it, whether or not it says so.
                self.accepted(bot, &turn)?;
                self.save(bot, live);
            }
            HarnessEvent::TextDone { part, text } => {
                let mut state = live.state.lock().unwrap();
                if let Some(turn) = state.turn.as_mut() {
                    match turn.parts.iter_mut().find(|(id, _)| *id == part) {
                        Some((_, known)) => *known = text,
                        None => turn.parts.push((part, text)),
                    }
                }
            }
            HarnessEvent::ApprovalRequested {
                req,
                tool,
                args,
                reason,
            } => self.approval_asked(bot, live, req, tool, args, reason),
            HarnessEvent::QuestionAsked { req, questions } => {
                self.question_asked(bot, live, &req, questions)
            }
            HarnessEvent::TurnEnded { turn, outcome } => {
                let ran = live.state.lock().unwrap().turn.take();
                let ran = ran.filter(|ran| ran.id == turn).unwrap_or(Running {
                    id: turn,
                    parts: Vec::new(),
                    mixed: false,
                });
                // Nobody waits for an answer any more.
                self.sessions
                    .approvals
                    .lock()
                    .unwrap()
                    .retain(|approval| approval.bot != bot);
                self.save(bot, live);
                self.turn_ended(bot, ran, outcome)?;
            }
            HarnessEvent::Exited { code } => {
                {
                    let mut all = self.sessions.live.lock().unwrap();
                    if all.get(bot).is_some_and(|known| Arc::ptr_eq(known, live)) {
                        all.remove(bot);
                    }
                }
                self.sessions
                    .approvals
                    .lock()
                    .unwrap()
                    .retain(|approval| approval.bot != bot);
                let closing = live.state.lock().unwrap().closing;
                if !closing {
                    let how = code.map_or("its program was ended".to_owned(), |code| {
                        format!("its program ended with exit code {code}")
                    });
                    self.sessions
                        .ended
                        .lock()
                        .unwrap()
                        .insert(bot.to_owned(), ("exited", how));
                }
                // What it had not confirmed, it may or may not have read.
                let mut store = self.store();
                let lost: Vec<_> = store
                    .messages(bot)
                    .iter()
                    .filter(|m| m.state == State::Delivering && m.session)
                    .map(|m| m.message_id.clone())
                    .collect();
                for id in lost {
                    store.change(bot, &id, Event::Failed, now, |m| {
                        m.state = State::Failed;
                        m.next_attempt_ms = None;
                        m.last_error = Some("the bot's program ended before it said that it has this message; send it again if it did not get to it".into());
                    })?;
                }
            }
            // For a chat that shows work as it happens.
            HarnessEvent::TextDelta { .. }
            | HarnessEvent::ToolStarted { .. }
            | HarnessEvent::ToolDone { .. }
            | HarnessEvent::Status { .. }
            | HarnessEvent::Usage { .. } => {}
        }
        Ok(())
    }

    /// The harness has the message: it is delivered.
    fn accepted(&self, bot: &str, message_id: &str) -> Result<(), ServiceError> {
        let mut store = self.store();
        if store
            .get(bot, message_id)
            .is_none_or(|m| m.state != State::Delivering || !m.session)
        {
            return Ok(());
        }
        store.change(bot, message_id, Event::Delivered, self.now(), |m| {
            m.state = State::Delivered;
            m.last_error = None;
        })?;
        if let Ok(config) = registry::load(&self.home, bot) {
            self.reflect(&mut store, &config)?;
        }
        Ok(())
    }

    /// Records what the bot said last in a turn as its answer, tied to the
    /// message that began it. A turn without words leaves nothing, unless it
    /// failed or was stopped.
    fn turn_ended(
        &self,
        bot: &str,
        ran: Running,
        outcome: harness::Outcome,
    ) -> Result<(), ServiceError> {
        let said = ran
            .parts
            .iter()
            .rev()
            .map(|(_, text)| text.trim())
            .find(|text| !text.is_empty())
            .unwrap_or_default();
        let (text, failed) = match outcome {
            harness::Outcome::Completed if said.is_empty() => return Ok(()),
            harness::Outcome::Completed => (said.to_owned(), false),
            harness::Outcome::Interrupted if said.is_empty() => (INTERRUPTED.to_owned(), false),
            harness::Outcome::Interrupted => (format!("{said}\n\n{INTERRUPTED}"), false),
            harness::Outcome::Failed(why) if said.is_empty() => (why, true),
            harness::Outcome::Failed(why) => (format!("{said}\n\n{why}"), true),
        };
        let turn = self.began_by(bot, &ran.id, ran.mixed);
        let config = registry::load(&self.home, bot)?;
        let mut store = self.store();
        store.reply(
            bot,
            NewReply {
                id: None,
                text: replies::clipped(&text),
                failed,
                turn,
                by_routine: false,
            },
            self.now(),
        )?;
        self.bring_answers(&mut store);
        self.reflect(&mut store, &config)?;
        Ok(())
    }

    // Approvals and questions

    fn approval_asked(
        &self,
        bot: &str,
        live: &Live,
        req: String,
        tool: String,
        args: Value,
        reason: Option<String>,
    ) {
        // What only looks, or suggests what the person then decides about, needs no question: as in a terminal.
        let coding =
            Settings::load(&self.home).is_ok_and(|settings| settings.coding.agent.is_some());
        if tool
            .strip_prefix(OWN_TOOLS)
            .is_some_and(|name| replies::unasked(coding).any(|harmless| harmless == name))
        {
            if let Err(e) = live.session.decide(&req, Decision::Allow) {
                eprintln!("nightherd-botd: cannot allow {bot} its own tool {tool}: {e}");
            }
            return;
        }
        let now = self.now();
        let approval = Approval {
            id: new_id('a', now),
            bot: bot.to_owned(),
            req,
            tool,
            args,
            reason,
            at: time::rfc3339(now),
            told: false,
        };
        self.sessions.approvals.lock().unwrap().push(approval);
    }

    /// A harness's own question to the person becomes a card in the chat, as
    /// `ask_person` makes one, and the harness is told to go on without the
    /// answer: that reaches it as a message. Whatever goes wrong, it is
    /// answered, so that it never stands still.
    fn question_asked(&self, bot: &str, live: &Live, req: &str, questions: Vec<Value>) {
        let texts: Vec<String> = questions
            .iter()
            .filter_map(|asked| asked["question"].as_str().map(str::to_owned))
            .collect();
        let asked = checked_questions(questions).and_then(|asked| {
            let mut store = self.store();
            // All of them or none.
            for (n, (question, choice)) in asked.into_iter().enumerate() {
                store.ask(
                    bot,
                    Some(format!("asked-{}-{n}", hash(&format!("{}{req}", live.key)))),
                    &question,
                    choice,
                    self.now(),
                )?;
            }
            Ok(())
        });
        let reason = match asked {
            Ok(()) => replies::SHOWN.to_owned(),
            Err(e) => format!(
                "This question cannot be shown to the person: {}. Ask it in your answer instead, and end your turn.",
                e.message
            ),
        };
        // As the answer to each question, which every harness passes on. One that takes none is refused with the same words.
        let answers = texts
            .into_iter()
            .map(|question| (question, json!(reason)))
            .collect();
        let answered = live
            .session
            .decide(req, Decision::Answer(answers))
            .or_else(|_| {
                live.session.decide(
                    req,
                    Decision::Deny {
                        reason: Some(reason),
                    },
                )
            });
        if let Err(e) = answered {
            eprintln!("nightherd-botd: cannot answer a question of {bot}: {e}");
        }
    }

    /// What harnesses ask before they use a tool, the oldest first.
    pub(super) fn approval_list(&self, params: Params) -> Reply {
        params.only(&["bot"])?;
        let bots = self.chosen_bots(&params)?;
        self.pump();
        let approvals = self.sessions.approvals.lock().unwrap();
        let waiting: Vec<_> = approvals
            .iter()
            .filter(|approval| bots.contains(&approval.bot))
            .collect();
        Ok(json!({ "approvals": to_json(&waiting)? }))
    }

    /// The person's answer to one of them. Nobody else's counts.
    pub(super) fn approval_decide(&self, params: Params) -> Reply {
        params.only(&["id", "allow", "reason", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let Some(allow) = params.optional::<bool>("allow")? else {
            return Err(ServiceError::new("invalid", "missing \"allow\""));
        };
        let reason = params.optional::<String>("reason")?;
        self.pump();
        let gone = || {
            ServiceError::new(
                "not_found",
                "nothing waits for this any more: the turn that asked went on or ended",
            )
        };
        let approval = {
            let mut approvals = self.sessions.approvals.lock().unwrap();
            let place = approvals
                .iter()
                .position(|approval| approval.id == id)
                .ok_or_else(gone)?;
            approvals.remove(place)
        };
        let live = self.live(&approval.bot).ok_or_else(gone)?;
        let decision = if allow {
            Decision::Allow
        } else {
            Decision::Deny { reason }
        };
        match live.session.decide(&approval.req, decision) {
            Ok(()) => Ok(json!({ "approval": to_json(&approval)?, "allowed": allow })),
            Err(HarnessError::NotWaiting(_)) => Err(gone()),
            Err(e) => {
                // It still waits.
                self.sessions.approvals.lock().unwrap().push(approval);
                Err(failed(e))
            }
        }
    }

    /// For `overview`: what waits for the person.
    pub(super) fn approvals_waiting(&self) -> Vec<Value> {
        let approvals = self.sessions.approvals.lock().unwrap();
        let waiting = approvals.iter().map(|approval| {
            json!({ "kind": "approval", "id": approval.id, "bot": approval.bot, "title": approval.tool, "text": about(approval), "at": approval.at })
        });
        waiting.collect()
    }

    /// Those that the person was not told of yet, each with its id for [`Self::approval_told`].
    pub(super) fn approval_notices(&self) -> Vec<(String, Value)> {
        let approvals = self.sessions.approvals.lock().unwrap();
        let untold = approvals.iter().filter(|approval| !approval.told).filter_map(|approval| {
            let config = registry::load(&self.home, &approval.bot).ok()?;
            let text = format!("It wants to use {}, and waits for you: {}", approval.tool, about(approval));
            let notice = json!({ "kind": "asks", "bot": config.id, "name": config.name, "text": text, "approval": approval.id });
            Some((format!("{APPROVAL}{}", approval.id), notice))
        });
        untold.collect()
    }

    pub(super) fn approval_told(&self, id: &str) {
        if let Some(approval) = self
            .sessions
            .approvals
            .lock()
            .unwrap()
            .iter_mut()
            .find(|approval| approval.id == id)
        {
            approval.told = true;
        }
    }
}

/// What a tool is asked for, in a line.
fn about(approval: &Approval) -> String {
    let args = match &approval.args {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        args => args.to_string(),
    };
    match &approval.reason {
        Some(reason) if !args.is_empty() => preview(&format!("{reason} {args}")),
        Some(reason) => preview(reason),
        None => preview(&args),
    }
}
