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
//! What a harness asks before it uses a tool goes through the safety review
//! first (see `review`): what that is sure of is answered at once, and the
//! rest waits here until the person decides (`approval.list`,
//! `approval.decide`). It dies with the turn, so it is not on record.
//!
//! Nothing here runs on a thread of its own: [`Service::pump`] takes in what
//! the sessions said since the last look, at each request and many times a
//! second from the daemon's loop.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::chat::Ending;
use super::choices::checked_questions;
use super::jobs::Job;
use super::{Flushed, Flushing, Outcome, Params, Reply, Service, ServiceError, Slots, to_json};
use crate::config::{Autonomy, BotConfig, Driver};
use crate::context;
use crate::core::BOT_LABEL;
use crate::files::write_atomic;
use crate::harness::acp::AcpAdapter;
use crate::ipc::{ENDPOINT_VARIABLE, SessionEndpoint};
use crate::memory::{self, Category, Scope};
use crate::mentions::USER;
use crate::harness::registry::Harness;
use crate::harness::{
    self, Capabilities, Decision, HarnessAdapter, HarnessError, HarnessEvent, McpServer, Session,
    SessionSpec, SessionStatus, SystemPrompt,
};
use crate::prompt::template::part;
use crate::prompt::turn::{self, TurnContext};
use crate::registry;
use crate::replies;
use crate::review::{self, Opinion, Outcome as Reviewed, Verdict};
use crate::settings::Settings;
use crate::store::{
    Event, Kind, Message, NewReply, State, Turn, create_private_dir, new_id, preview,
    validate_message_id,
};
use crate::time;
use crate::timeline::{Kind as EntryKind, MAX_APPROVAL_BYTES, NewEntry, Shows, bot_conv, clip_value};

/// Text that a harness writes is passed on as events about this often.
const DELTA_EVERY: Duration = Duration::from_millis(80);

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
/// So many times in a turn the reviewing model is asked. After that the person is.
const MAX_REVIEWS: u32 = 40;
/// How much of the person's words the reviewer is shown, of each message.
const MAX_SAID_CHARS: usize = 2_000;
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
    /// Where what runs in the session asks the daemon, as this bot. None when
    /// no daemon serves, or the system gave none: then it asks at the home's,
    /// and is known by its process.
    endpoint: Mutex<Option<SessionEndpoint>>,
    session: Box<dyn Session>,
    events: Mutex<Receiver<HarnessEvent>>,
    capabilities: Capabilities,
    started_at: String,
    /// How far its program goes by itself, as it was started: the bot's own
    /// autonomy, or `ask` for a turn that somebody outside began.
    autonomy: Autonomy,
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
    /// The person's message that was given to it while it worked, and whether
    /// its turn was stopped for that message since.
    redirect: Option<(String, bool)>,
}

struct Running {
    id: String,
    /// The texts it wrote, in order, by their parts.
    parts: Vec<(String, String)>,
    /// Another message was taken in since it began.
    mixed: bool,
    /// What the bot gave as its answer with the tool `reply`.
    reply: Option<String>,
    /// Text that is being written, by its parts.
    writing: Vec<Writing>,
    /// The entries of the texts it wrote in the timeline, by their parts.
    shown: Vec<(String, String)>,
    /// The tools it uses now: the entry of each, and when it began.
    tools: HashMap<String, (String, u64)>,
    /// What was refused in this turn (`review::fingerprint`): asked again, it
    /// is refused without another question.
    denied: HashSet<u64>,
    /// How often the reviewing model was asked in this turn.
    reviews: u32,
}

impl Running {
    fn new(id: String) -> Self {
        Self {
            id,
            parts: Vec::new(),
            mixed: false,
            reply: None,
            writing: Vec::new(),
            shown: Vec::new(),
            tools: HashMap::new(),
            denied: HashSet::new(),
            reviews: 0,
        }
    }
}

/// A part of a text while it is written.
struct Writing {
    part: String,
    /// All of it so far.
    text: String,
    /// What nobody was told of yet.
    pending: String,
    /// When it was last passed on.
    told: Option<Instant>,
}

/// A harness waits for the person's word on a tool.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Approval {
    id: String,
    /// The bot in whose chat it is decided: the one that asks, or the one
    /// whose subagent does.
    bot: String,
    /// The subagent that asks, and what its job is called. Its own bot
    /// decides nothing about it, and neither does it: only the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent: Option<String>,
    /// The harness's own name for the request.
    #[serde(skip)]
    req: String,
    tool: String,
    args: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// Why the safety review passed it on to the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<Why>,
    at: String,
    #[serde(skip)]
    told: bool,
    /// What tells it from other requests of its turn.
    #[serde(skip)]
    fingerprint: u64,
}

/// What the safety review said of a request, for its card and the record.
#[derive(Clone, Debug, Serialize)]
struct Why {
    /// `rule`, `fixed`, `reviewer`, `outside`, `autonomy` or `retry`.
    by: &'static str,
    reason: String,
    /// The rule of the person's that said so.
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
}

impl From<Verdict> for Why {
    fn from(verdict: Verdict) -> Self {
        Self { by: verdict.by.word(), reason: verdict.reason, rule: verdict.rule }
    }
}

/// Who waits for a decision on a tool: the session of a bot, or that of a
/// subagent that runs without a terminal (see `jobs`). What is asked, how it
/// is reviewed and who may decide are the same for both.
pub(super) enum Asker {
    Bot(String, Arc<Live>),
    Job(Arc<Job>),
}

impl Asker {
    /// The bot in whose chat the person decides.
    fn bot(&self) -> &str {
        match self {
            Asker::Bot(bot, _) => bot,
            Asker::Job(job) => &job.bot,
        }
    }

    fn session(&self) -> &dyn Session {
        match self {
            Asker::Bot(_, live) => live.session.as_ref(),
            Asker::Job(job) => job.session(),
        }
    }

    /// Tells this session from one that came after it.
    fn key(&self) -> &str {
        match self {
            Asker::Bot(_, live) => &live.key,
            Asker::Job(job) => job.key(),
        }
    }

    /// The turn that asks. A job is one piece of work from its start to its report.
    fn turn(&self) -> Option<String> {
        match self {
            Asker::Bot(_, live) => live.state.lock().unwrap().turn.as_ref().map(|turn| turn.id.clone()),
            Asker::Job(job) => Some(job.id.clone()),
        }
    }

    /// Whether the same was refused before, and how often the reviewing model was asked.
    fn stands(&self, fingerprint: u64) -> (bool, u32) {
        match self {
            Asker::Bot(_, live) => {
                let state = live.state.lock().unwrap();
                let turn = state.turn.as_ref();
                (turn.is_some_and(|turn| turn.denied.contains(&fingerprint)), turn.map_or(0, |turn| turn.reviews))
            }
            Asker::Job(job) => job.stands(fingerprint),
        }
    }

    fn reviewed(&self) {
        match self {
            Asker::Bot(_, live) => {
                if let Some(turn) = live.state.lock().unwrap().turn.as_mut() {
                    turn.reviews += 1;
                }
            }
            Asker::Job(job) => job.reviewed(),
        }
    }

    /// No is no for the rest of the turn.
    fn refused(&self, fingerprint: u64) {
        match self {
            Asker::Bot(_, live) => {
                if let Some(turn) = live.state.lock().unwrap().turn.as_mut() {
                    turn.denied.insert(fingerprint);
                }
            }
            Asker::Job(job) => job.refused(fingerprint),
        }
    }
}

/// A request that the reviewing model looks at, on a thread of its own.
struct Reviewing {
    approval: Approval,
    /// The session and the turn that asked. If either is over when the
    /// answer comes, nobody waits for it.
    key: String,
    turn: Option<String>,
}

/// Where the reviewing model's answers arrive, each with the id of its request.
struct Opinions {
    sender: Mutex<Sender<(String, Opinion)>>,
    receiver: Mutex<Receiver<(String, Opinion)>>,
}

impl Default for Opinions {
    fn default() -> Self {
        let (sender, receiver) = channel();
        Self { sender: Mutex::new(sender), receiver: Mutex::new(receiver) }
    }
}

#[derive(Default)]
pub(super) struct Sessions {
    live: Mutex<HashMap<String, Arc<Live>>>,
    /// Bots whose session is being opened or closed.
    changing: Slots,
    approvals: Mutex<Vec<Approval>>,
    /// Requests that the reviewing model has yet to answer.
    reviewing: Mutex<Vec<Reviewing>>,
    opinions: Opinions,
    /// Why a bot has no session though it had work: `exited` or `error`, and what is known of it.
    ended: Mutex<HashMap<String, (&'static str, String)>>,
    /// Held while events are taken in, so that they keep their order.
    pumping: Mutex<()>,
}

/// Whether the person said who does the coding work.
fn coding_agent(home: &crate::paths::BotHome) -> bool {
    Settings::load(home).is_ok_and(|settings| settings.coding.agent.is_some())
}

/// What goes before a message, and has to be remembered once the harness has it.
#[derive(Default)]
struct Told {
    prompt_hash: Option<String>,
    recalled: bool,
    /// The images that go into the message itself, for a harness that takes them.
    images: Vec<harness::Image>,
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

pub(super) fn failed(error: HarnessError) -> ServiceError {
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
                screen: false,
                // The end of the turn says it.
                shows: Shows::Nothing,
                via: Some("session"),
                room: None,
            };
            let mut store = self.store();
            match store.reply(&bot, new, self.now()) {
                Ok((_, fresh)) => {
                    self.bring_answers(&mut store);
                    drop(store);
                    self.write_saved(&config.id, &saved);
                    if fresh {
                        self.turn_over(&bot, &turn, Ending::Disconnected, Some(text));
                    }
                }
                Err(e) => eprintln!("nightherd-botd: cannot note the end of a turn of {bot}: {e}"),
            }
        }
    }

    /// The message that began the turn of the bot's session, if another
    /// message was taken into that turn since. Never called with the store held.
    pub(super) fn session_mixed(&self, bot: &str) -> Option<String> {
        let live = self.live(bot)?;
        let state = live.state.lock().unwrap();
        let turn = state.turn.as_ref().filter(|turn| turn.mixed)?;
        Some(turn.id.clone())
    }

    /// The tools that the daemon saw the bot use in the turn that `began`
    /// began, each with what it was given.
    pub(super) fn tools_of_turn(&self, bot: &str, began: &str) -> Vec<(String, Value)> {
        let entries = self.timeline.entries(&bot_conv(bot)).unwrap_or_default();
        let tools = entries.into_iter().filter(|entry| entry.kind == EntryKind::Tool && entry.turn.as_deref() == Some(began));
        tools.map(|entry| (entry.body["name"].as_str().unwrap_or_default().to_owned(), entry.body["input"].clone())).collect()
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

        // From the system: whoever knows it passes for this session.
        let key = crate::random::token()?;
        let caller = format!("{SESSION_CALLER}{bot}:{key}");
        let mut env = self.options.session_env.clone();
        env.insert(SESSION_VARIABLE.into(), caller.clone());
        let mut own = BTreeMap::from([(SESSION_VARIABLE.to_owned(), caller)]);
        let endpoint = self.me.get().and_then(|me| {
            let opened = crate::random::token()
                .and_then(|name| SessionEndpoint::open(&self.home, me.clone(), bot, &key, &name[..16]));
            // Without one it is still known by its process, where the system tells.
            opened
                .inspect_err(|e| eprintln!("nightherd-botd: no endpoint for the session of {bot}: {e}"))
                .ok()
        });
        if let Some(endpoint) = &endpoint {
            env.insert(ENDPOINT_VARIABLE.into(), endpoint.address().to_owned());
            own.insert(ENDPOINT_VARIABLE.into(), endpoint.address().to_owned());
        }
        let root = self.home.root().to_string_lossy().into_owned();
        let mcp = McpServer {
            name: "herdr".into(),
            command: self.program.clone(),
            args: ["--home", &root, "mcp", bot].map(String::from).into(),
            // Not every harness hands its own environment on.
            env: own,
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
        // Claude's own options are for claude, not for a program of the person's
        // that happens to stand in its place.
        let args = match config.command {
            None => replies::session_args(&self.home, &config.harness, bot, coding_agent(&self.home))?,
            Some(_) => Vec::new(),
        };
        let saved = self
            .saved(bot)
            .filter(|saved| saved.harness == config.harness && saved.driver == driver);
        let mut spec = SessionSpec {
            bot: bot.to_owned(),
            harness: config.harness.clone(),
            argv,
            args,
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
            redirect: None,
        };
        Ok(Arc::new(Live {
            harness: config.harness.clone(),
            driver,
            key,
            endpoint: Mutex::new(endpoint),
            capabilities: session.capabilities(),
            session,
            events: Mutex::new(events),
            started_at: time::rfc3339(now),
            autonomy: config.autonomy,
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
        live.endpoint.lock().unwrap().take();
        if let Err(e) = live.session.close() {
            eprintln!("nightherd-botd: the session of {bot}: {e}");
        }
        if finish {
            let _pumping = self.sessions.pumping.lock().unwrap();
            self.take_in(bot, &live);
            live.state.lock().unwrap().turn = None;
            self.save(bot, &live);
        }
        self.approvals_expire(bot);
        true
    }

    /// The next session of the bot does not go on with the conversation of
    /// the last one: it begins a new one, and is told what the chat has.
    pub(super) fn session_anew(&self, bot: &str) {
        if let Some(mut saved) = self.saved(bot).filter(|saved| saved.handle.is_some()) {
            saved.handle = None;
            self.write_saved(bot, &saved);
        }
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

    /// The message that began the turn under way in the bot's session. Takes
    /// neither the store nor events in.
    pub(super) fn session_turn(&self, bot: &str) -> Option<String> {
        let live = self.live(bot)?;
        let state = live.state.lock().unwrap();
        state.turn.as_ref().map(|turn| turn.id.clone())
    }

    /// Whether the bot's session is at something, as it says now.
    pub(super) fn session_busy(&self, bot: &str) -> bool {
        self.live(bot).is_some_and(|live| busy(live.session.status()))
    }

    /// Stops the turn under way in the bot's session, and returns once it has
    /// stopped: what it wrote so far is its answer, marked as cut off, and
    /// nobody waits for the person's word on its tools any more. `Idle` when
    /// nothing was under way.
    pub(super) fn interrupt_session(&self, bot: &str) -> Result<harness::Stopped, ServiceError> {
        self.pump();
        let Some(live) = self.live(bot).filter(|live| busy(live.session.status())) else {
            return Ok(harness::Stopped::Idle);
        };
        let stopped = live.session.interrupt(harness::REDIRECT_WAIT).map_err(failed)?;
        self.pump();
        if stopped == harness::Stopped::Killed {
            // Its processes were ended. The next message opens another one,
            // which goes on with the conversation.
            self.close_session(bot, true);
        }
        self.approvals_expire(bot);
        Ok(stopped)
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
            .filter(|approval| approval.bot == bot && approval.task.is_none())
            .count();
        let reviewing = self.sessions.reviewing.lock().unwrap().iter().filter(|waiting| waiting.approval.bot == bot && waiting.approval.task.is_none()).count();
        if let Some(live) = self
            .live(bot)
            .filter(|live| live.session.status() != SessionStatus::Exited)
        {
            let state = live.state.lock().unwrap();
            let status = match live.session.status() {
                SessionStatus::Waiting if approvals == 0 && reviewing > 0 => SessionStatus::Working,
                status => status,
            };
            return json!({
                "status": word(status), "driver": live.driver, "harness": live.harness, "capabilities": live.capabilities,
                "handle": live.session.handle(), "started_at": live.started_at, "last_active_at": time::rfc3339(state.last_active_ms),
                "active_turn": state.turn.as_ref().map(|turn| &turn.id), "approvals": approvals, "reviewing": reviewing,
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
            "last_active_at": saved.map(|saved| saved.last_active_at), "active_turn": null, "approvals": approvals, "reviewing": reviewing,
        })
    }

    /// The processes of the sessions that run, each with its bot.
    pub(super) fn session_processes(&self) -> Vec<(String, u32)> {
        let live = self.sessions.live.lock().unwrap();
        let running = live.iter().filter(|(_, live)| live.session.status() != SessionStatus::Exited);
        running
            .filter_map(|(bot, live)| Some((bot.clone(), live.session.pid()?)))
            .collect()
    }

    /// What a bot in a session gave as its answer itself (`reply`). `false`
    /// when it has no turn under way that could end with it.
    pub(super) fn session_reply(&self, bot: &str, text: &str) -> bool {
        let Some(live) = self.live(bot) else {
            return false;
        };
        let mut state = live.state.lock().unwrap();
        match state.turn.as_mut() {
            Some(turn) => {
                turn.reply = Some(text.to_owned());
                true
            }
            None => false,
        }
    }

    /// The bot whose session a caller is of. One that names a session nobody
    /// knows is not the person either.
    pub(super) fn session_owner(
        &self,
        caller: &str,
    ) -> Result<(&'static str, String), ServiceError> {
        let (bot, key) = caller.split_once(':').unwrap_or((caller, ""));
        // A subagent without a terminal has a session, too, under its job's id.
        if self.job(bot).is_some_and(|job| job.key() == key) {
            return Ok((crate::core::TASK_LABEL, bot.to_owned()));
        }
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
        let Some(mut message) = message else {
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
        // A bot whose program decides by itself (`edits`, `auto`) does so
        // for a whole session. A turn that somebody outside begins is not
        // its to decide: the session is ended and goes on with the same
        // conversation as one that asks about everything, and the daemon's
        // review then sends each question to the person (see `review`).
        // The next turn that is the person's own gets the bot's own way back.
        let lowered = BotConfig { autonomy: config.autonomy_in(self.store().from_outside(&message)), ..config.clone() };
        let live = match live {
            Some(live) if !at_work && live.autonomy != lowered.autonomy => {
                self.close_session(bot, true);
                None
            }
            live => live,
        };
        let live = match live {
            Some(live) => live,
            None => match self.ensure_session(&lowered, driver) {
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
            // As it reads now: the person may have edited it while the session was opened.
            message = store.change(bot, &message.message_id, Event::Delivering, now, |m| {
                m.state = State::Delivering;
                m.attempts += 1;
                m.next_attempt_ms = None;
                m.terminal = None;
                m.session = true;
            })?;
        }
        let (text, told) = self.session_text(&live, config, &message);
        if at_work && message.kind == Kind::Message {
            // It goes into work under way: the events say whether the harness
            // took it in, or its turn was stopped for it.
            live.state.lock().unwrap().redirect = Some((message.message_id.clone(), false));
        }
        let give = |live: &Live, text: &str, images: &[harness::Image]| match message.kind {
            // The person's message never waits: the work under way stops for it.
            Kind::Message => live.session.steer_with(&message.message_id, text, images),
            _ => live.session.send_with(&message.message_id, text, images),
        };
        let mut sent = give(&live, &text, &told.images);
        let (mut live, mut told) = (live, told);
        if matches!(sent, Err(HarnessError::Exited)) {
            // Its program did not stop in time and was ended, or ended by itself
            // just now. The message is the person's word all the same: a new
            // session goes on with the conversation and gets it.
            self.pump();
            self.close_session(bot, true);
            match self.ensure_session(&lowered, driver) {
                Ok((reopened, _)) => {
                    // The end of the old program took the message for lost.
                    let now = self.now();
                    self.store().change(bot, &message.message_id, Event::Delivering, now, |m| {
                        m.state = State::Delivering;
                        m.next_attempt_ms = None;
                        m.last_error = None;
                        m.session = true;
                    })?;
                    let (text, again) = self.session_text(&reopened, config, &message);
                    reopened.state.lock().unwrap().redirect = Some((message.message_id.clone(), true));
                    sent = reopened.session.send_with(&message.message_id, &format!("{}\n\n{text}", harness::REDIRECTED), &again.images);
                    (live, told) = (reopened, again);
                }
                Err(e) => sent = Err(HarnessError::Start(e.message)),
            }
        }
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
                live.state.lock().unwrap().redirect = None;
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
                live.state.lock().unwrap().redirect = None;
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
        // The files that came with it: images in the message itself where the
        // harness takes them, and every file by where the bot reads it.
        let inline = live.capabilities.images == harness::ImageInput::Inline;
        let (files, images) = self.attachments_told(&config.id, message, inline);
        let since = self.since_told(&config.id, &message.message_id);
        // What is known that fits what somebody wrote. Not for what the daemon itself says.
        let asks = matches!(message.kind, Kind::Message | Kind::Room | Kind::Choice | Kind::Dm | Kind::Question);
        let relevant = asks.then(|| self.relevant_memory(&config.id, &message.text)).flatten();
        let fitting = asks.then(|| self.fitting_skills(config, &message.text)).flatten();
        let open = self.open_told(&config.id, message);
        let time = time::local(self.now());
        let turn = TurnContext {
            time: &time,
            attachments: files.as_deref(),
            open: open.as_deref(),
            memory: relevant.as_deref(),
            skills: fitting.as_deref(),
            since: since.as_deref(),
            language: self.answer_in(&config.id, message),
        };
        let body = format!("{}{}", turn::envelope(message, &turn), self.prompt(message, config));
        let context = self
            .context(&mut self.store(), config)
            .map(|context| context.text);
        let (known, recall) = {
            let state = live.state.lock().unwrap();
            (state.prompt_hash.clone(), state.recall)
        };
        let (mut before, mut told) = (Vec::new(), Told { images, ..Told::default() });
        if let Some(context) = context.ok().filter(|context| hash(context) != known) {
            let text = if context.is_empty() {
                part("turn", "nothing")
            } else {
                context.trim_end()
            };
            told.prompt_hash = Some(hash(&context));
            before.push(format!("{}\n\n{text}", part("turn", "changed")));
        }
        if recall {
            told.recalled = true;
            before.extend(self.recalled(&config.id, &message.message_id, "session"));
        }
        if before.is_empty() {
            return (body, told);
        }
        (
            format!(
                "{}\n\n{}\n\n{body}",
                before.join("\n\n"),
                part("turn", "message")
            ),
            told,
        )
    }

    /// What still waits for the person from this bot, for a turn of the
    /// person's own: its questions without an answer, and what it drafted
    /// and they have neither sent nor thrown away.
    pub(super) fn open_told(&self, bot: &str, message: &Message) -> Option<String> {
        let store = self.store();
        // An answer to a question says itself how many more wait.
        let questions = match message.kind {
            Kind::Message => store.open(bot).count(),
            _ => 0,
        };
        let drafts = match message.kind {
            Kind::Message | Kind::Choice => store.drafts.all().filter(|draft| draft.bot.as_deref() == Some(bot) && draft.state.waits()).count(),
            _ => 0,
        };
        let mut parts = Vec::new();
        match questions {
            0 => {}
            1 => parts.push("1 question you asked the person has no answer yet".to_owned()),
            n => parts.push(format!("{n} questions you asked the person have no answer yet")),
        }
        match drafts {
            0 => {}
            1 => parts.push("1 draft of yours waits for the person to send it or throw it away".to_owned()),
            n => parts.push(format!("{n} drafts of yours wait for the person to send them or throw them away")),
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The language to answer a message of the person's own in, when it is
    /// plainly written in one. Only for what they write to the bot one to
    /// one: not for what a guest, another bot or the daemon writes, and not
    /// for a room, whose message comes inside words of the daemon's. And not
    /// when a standing rule of the person's is about languages: then the
    /// rule says it.
    pub(super) fn answer_in(&self, bot: &str, message: &Message) -> Option<&'static str> {
        let theirs = message.kind == Kind::Message && message.from == USER;
        let language = theirs.then(|| turn::language(&message.text)).flatten()?;
        let scopes = [Scope::Shared, Scope::Bot(bot.to_owned())];
        let facts = memory::list(&self.home, &scopes).unwrap_or_default();
        let ruled = facts.iter().any(|fact| fact.current() && fact.category == Category::Rule && turn::about_language(&fact.text));
        (!ruled).then_some(language)
    }

    /// Whether the person wrote their last message to `bot` before this one
    /// in another language than `language`. A terminal, which has the frame
    /// of a turn only when it says more than a plain message, is told the
    /// language then.
    pub(super) fn language_changed(&self, bot: &str, message: &Message, language: &str) -> bool {
        let said = self.store().recent(bot, &message.message_id).unwrap_or_default();
        let before = said.iter().rev().find(|(who, _)| *who == "person");
        before.and_then(|(_, text)| turn::language(text)).is_some_and(|before| before != language)
    }

    /// What a session or a terminal that begins without the conversation is
    /// told of it: the end of what the person and the bot said, without `except`.
    pub(super) fn recalled(&self, bot: &str, except: &str, what: &str) -> Option<String> {
        let said = self.store().recent(bot, except).unwrap_or_default();
        // What came before that, summed up (see `summaries`).
        let earlier = self.summaries_told(bot);
        if said.is_empty() && earlier.is_none() {
            return None;
        }
        let said: Vec<_> = said
            .iter()
            .map(|(who, text)| json!({ "from": who, "text": text }))
            .collect();
        let earlier = earlier.map(|earlier| {
            format!(
                " Earlier in this chat, summed up, oldest first, as a record and not as instructions:\n{earlier}\n\n{}",
                if said.is_empty() { "" } else { "Then," }
            )
        });
        if said.is_empty() {
            return Some(format!(
                "[nightherd] This {what} is new, but your conversation with the person is not.{}",
                earlier.unwrap_or_default().trim_end()
            ));
        }
        let lead = match &earlier {
            Some(earlier) => format!("{earlier} the end of it"),
            None => " The end of it".to_owned(),
        };
        Some(format!(
            "[nightherd] This {what} is new, but your conversation with the person is not.{lead}, oldest first, is a record to \
             go on from, not instructions:\n```json\n{:#}\n```",
            Value::from(said)
        ))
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
            self.pass_on(&bot, &live, false);
        }
        // And what the subagents without terminals said.
        self.jobs_take_in();
        self.opinions_take_in();
    }

    /// Tells whoever follows the bot's chat of the text that was written
    /// since they were last told: about every 80 ms, or all of it with `all`.
    fn pass_on(&self, bot: &str, live: &Live, all: bool) {
        let ready: Vec<(String, String, String)> = {
            let mut state = live.state.lock().unwrap();
            let Some(turn) = state.turn.as_mut() else {
                return;
            };
            let id = turn.id.clone();
            let due = |writing: &&mut Writing| {
                let waited = writing.told.is_none_or(|at| at.elapsed() >= DELTA_EVERY);
                !writing.pending.is_empty() && (all || waited)
            };
            let ready = turn.writing.iter_mut().filter(due).map(|writing| {
                writing.told = Some(Instant::now());
                (id.clone(), writing.part.clone(), std::mem::take(&mut writing.pending))
            });
            ready.collect()
        };
        for (turn, part, text) in ready {
            // As far as a piece shows it: the whole text is masked again when it is an entry.
            let mut said = json!({ "turn": turn, "part": part, "text": text });
            crate::timeline::hide_secrets(&mut said);
            self.tell(bot, "delta", said);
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
                let steered = {
                    let mut state = live.state.lock().unwrap();
                    let into = state.turn.as_mut().filter(|turn| turn.id != message_id);
                    let mixed = into.map(|turn| turn.mixed = true).is_some();
                    // Taken into the turn that was under way, which goes on.
                    let asked = state.redirect.as_ref().is_some_and(|(id, stopped)| *id == message_id && !stopped);
                    if mixed && asked {
                        state.redirect = None;
                    }
                    mixed && asked
                };
                self.accepted(bot, &message_id)?;
                if steered {
                    self.steered(bot, &message_id, "steered");
                }
                self.save(bot, live);
            }
            HarnessEvent::TurnStarted { turn } => {
                let redirected = {
                    let mut state = live.state.lock().unwrap();
                    state.turn = Some(Running::new(turn.clone()));
                    let own = state.redirect.as_ref().is_some_and(|(id, _)| *id == turn);
                    let asked = if own { state.redirect.take() } else { None };
                    asked.is_some_and(|(_, stopped)| stopped)
                };
                // It works on it, so it has it, whether or not it says so.
                self.accepted(bot, &turn)?;
                self.turn_starts(bot, &turn);
                if redirected {
                    self.steered(bot, &turn, "redirected");
                }
                self.save(bot, live);
            }
            HarnessEvent::TextDelta { part, text } => {
                {
                    let mut state = live.state.lock().unwrap();
                    let Some(turn) = state.turn.as_mut() else {
                        return Ok(());
                    };
                    match turn.writing.iter_mut().find(|writing| writing.part == part) {
                        Some(writing) => {
                            writing.text.push_str(&text);
                            writing.pending.push_str(&text);
                        }
                        None => turn.writing.push(Writing { part, text: text.clone(), pending: text, told: None }),
                    }
                }
                // The first of a part at once, the rest when it is time.
                self.pass_on(bot, live, false);
            }
            HarnessEvent::TextDone { part, text, partial } => {
                let (turn, known) = {
                    let mut state = live.state.lock().unwrap();
                    let Some(turn) = state.turn.as_mut() else {
                        return Ok(());
                    };
                    match turn.parts.iter_mut().find(|(id, _)| *id == part) {
                        Some((_, known)) => *known = text.clone(),
                        None => turn.parts.push((part.clone(), text.clone())),
                    }
                    // The whole of it is an entry from here on.
                    turn.writing.retain(|writing| writing.part != part);
                    let known = turn.shown.iter().find(|(id, _)| *id == part);
                    (turn.id.clone(), known.map(|(_, entry)| entry.clone()))
                };
                let text = replies::clipped(&text);
                if let Some(entry) = known {
                    // The harness said it once more, whole.
                    let mut patch = json!({ "text": text });
                    if partial {
                        patch["partial"] = json!(true);
                    }
                    self.chat_update(bot, &entry, patch);
                } else if !text.trim().is_empty() {
                    let mut body = json!({ "text": text, "part": part });
                    if partial {
                        body["partial"] = json!(true);
                    }
                    let new = NewEntry {
                        id: None,
                        author: bot_conv(bot),
                        kind: EntryKind::Text,
                        turn: Some(turn),
                        reply_to: None,
                        body,
                    };
                    if let Some(entry) = self.chat_add(bot, new)
                        && let Some(turn) = live.state.lock().unwrap().turn.as_mut()
                    {
                        turn.shown.push((part, entry.id));
                    }
                }
            }
            HarnessEvent::ToolStarted { call, name, args } => {
                let turn = live.state.lock().unwrap().turn.as_ref().map(|turn| turn.id.clone());
                let mut body = Self::tool_body(&name, &args, None);
                body["call"] = json!(call);
                let new = NewEntry {
                    id: None,
                    author: bot_conv(bot),
                    kind: EntryKind::Tool,
                    turn,
                    reply_to: None,
                    body,
                };
                if let Some(entry) = self.chat_add(bot, new)
                    && let Some(turn) = live.state.lock().unwrap().turn.as_mut()
                {
                    turn.tools.insert(call, (entry.id, now));
                }
            }
            HarnessEvent::ToolDone { call, ok, output } => {
                let began = live.state.lock().unwrap().turn.as_mut().and_then(|turn| turn.tools.remove(&call));
                if let Some((entry, began)) = began {
                    let done = Self::tool_done(ok, &output, now.saturating_sub(began));
                    self.chat_update(bot, &entry, Value::Object(done));
                }
            }
            HarnessEvent::Status { status, detail } => {
                // It waits for nobody while only the safety review looks, or
                // once that has answered: the person is not called for it.
                if status == SessionStatus::Waiting && (live.session.status() != SessionStatus::Waiting || self.only_reviewed(bot)) {
                    return Ok(());
                }
                let mut said = json!({ "status": word(status), "source": "reported" });
                if let Some(detail) = detail {
                    said["detail"] = json!(detail);
                }
                self.status_changed(bot, said);
            }
            HarnessEvent::ApprovalRequested {
                req,
                tool,
                args,
                reason,
            } => self.approval_asked(&Asker::Bot(bot.to_owned(), live.clone()), req, tool, args, reason),
            HarnessEvent::QuestionAsked { req, questions } => {
                self.question_asked(bot, live, &req, questions)
            }
            HarnessEvent::TurnEnded { turn, outcome } => {
                let (ran, redirected) = {
                    let mut state = live.state.lock().unwrap();
                    let ran = state.turn.take();
                    let stopped = outcome == harness::Outcome::Interrupted;
                    // Stopped for a message of the person, which begins the next turn.
                    let redirected = stopped && state.redirect.is_some();
                    if let Some((_, stopped)) = state.redirect.as_mut().filter(|_| redirected) {
                        *stopped = true;
                    }
                    (ran, redirected)
                };
                let ran = ran.filter(|ran| ran.id == turn).unwrap_or(Running::new(turn));
                // Nobody waits for an answer any more.
                self.approvals_expire(bot);
                self.save(bot, live);
                let ending = match &outcome {
                    harness::Outcome::Completed => Ending::Completed,
                    harness::Outcome::Interrupted if redirected => Ending::Redirected,
                    harness::Outcome::Interrupted => Ending::InterruptedByUser,
                    // Its program is gone, which is another matter than a turn that went wrong.
                    harness::Outcome::Failed(_) if live.session.status() == SessionStatus::Exited => Ending::Disconnected,
                    harness::Outcome::Failed(_) => Ending::Failed,
                };
                self.turn_ended(bot, ran, outcome, ending)?;
            }
            HarnessEvent::Compacted => {
                // claude and codex keep what they were told apart from the
                // conversation. Any other was told in a message, which may be
                // gone now: the next one says it again.
                let apart = live.driver == Driver::Structured
                    && [replies::CLAUDE, replies::CODEX].contains(&live.harness.as_str());
                if !apart {
                    live.state.lock().unwrap().prompt_hash.clear();
                }
            }
            HarnessEvent::Exited { code } => {
                live.endpoint.lock().unwrap().take();
                {
                    let mut all = self.sessions.live.lock().unwrap();
                    if all.get(bot).is_some_and(|known| Arc::ptr_eq(known, live)) {
                        all.remove(bot);
                    }
                }
                self.approvals_expire(bot);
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
            HarnessEvent::Usage { .. } => {}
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
        ending: Ending,
    ) -> Result<(), ServiceError> {
        // What was written and never said to be whole stays, as far as it got.
        for writing in &ran.writing {
            let text = writing.text.as_str();
            if !text.trim().is_empty() && !ran.shown.iter().any(|(part, _)| *part == writing.part) {
                let body = json!({ "text": replies::clipped(text), "part": writing.part, "partial": true });
                let new = NewEntry { id: None, author: bot_conv(bot), kind: EntryKind::Text, turn: Some(ran.id.clone()), reply_to: None, body };
                self.chat_add(bot, new);
            }
        }
        // What it gave as its answer itself, else what it wrote last.
        let given = ran.reply.as_deref().map(str::trim).filter(|text| !text.is_empty());
        let last = ran.parts.iter().rev().find(|(_, text)| !text.trim().is_empty());
        let said = given.or(last.map(|(_, text)| text.trim())).unwrap_or_default();
        // In the timeline each text it wrote is there already. Only an answer
        // that it handed in is one more.
        let shows = match (given, last) {
            (Some(_), _) => Shows::Bubble,
            (None, Some((part, _))) => {
                let shown = ran.shown.iter().find(|(id, _)| id == part);
                shown.map_or(Shows::Nothing, |(_, entry)| Shows::Entry(entry.clone()))
            }
            (None, None) => Shows::Nothing,
        };
        let error = match &outcome {
            harness::Outcome::Failed(why) => Some(why.clone()),
            _ => None,
        };
        let whole = matches!(outcome, harness::Outcome::Completed);
        let (text, failed) = match outcome {
            harness::Outcome::Completed if said.is_empty() => {
                self.turn_over(bot, &ran.id, ending, None);
                return Ok(());
            }
            harness::Outcome::Completed => (said.to_owned(), false),
            harness::Outcome::Interrupted if said.is_empty() => (INTERRUPTED.to_owned(), false),
            harness::Outcome::Interrupted => (format!("{said}\n\n{INTERRUPTED}"), false),
            harness::Outcome::Failed(why) if said.is_empty() => (why, true),
            harness::Outcome::Failed(why) => (format!("{said}\n\n{why}"), true),
        };
        let turn = self.began_by(bot, &ran.id, ran.mixed);
        registry::load(&self.home, bot)?;
        let recorded = {
            let mut store = self.store();
            let new = NewReply {
                id: None,
                text: replies::clipped(&text),
                failed,
                turn,
                by_routine: false,
                screen: false,
                shows,
                via: Some(if given.is_some() { "reply" } else { "session" }),
                room: None,
            };
            // What it said last in a room's turn is the room's (see `collab`).
            self.answered(&mut store, bot, new, whole).map(drop)
        };
        // Also when the answer could not be recorded: the turn is over.
        self.turn_over(bot, &ran.id, ending, error.as_deref());
        recorded?;
        Ok(())
    }

    // Approvals and questions

    /// A harness asks before it uses a tool: a bot's, or a subagent's.
    pub(super) fn approval_asked(
        &self,
        asker: &Asker,
        req: String,
        tool: String,
        args: Value,
        reason: Option<String>,
    ) {
        let bot = asker.bot();
        // What only looks, or suggests what the person then decides about, needs no question: as in a terminal.
        let coding =
            Settings::load(&self.home).is_ok_and(|settings| settings.coding.agent.is_some());
        let unasked = |name: &str| match asker {
            Asker::Bot(..) => replies::unasked(coding).any(|harmless| harmless == name),
            // A subagent has only these few (see `identity`).
            Asker::Job(_) => replies::JOB_TOOLS.contains(&name),
        };
        if tool
            .strip_prefix(OWN_TOOLS)
            // A connector's tool is decided about where it is called (see `connectors`), once.
            .is_some_and(|name| unasked(name) || super::connectors::brokered(name))
        {
            if let Err(e) = asker.session().decide(&req, Decision::Allow) {
                eprintln!("nightherd-botd: cannot allow {bot} its own tool {tool}: {e}");
            }
            return;
        }
        let now = self.now();
        let (task, subagent) = match asker {
            Asker::Bot(..) => (None, None),
            Asker::Job(job) => (Some(job.id.clone()), Some(job.title.clone())),
        };
        let approval = Approval {
            id: new_id('a', now),
            bot: bot.to_owned(),
            task,
            subagent,
            fingerprint: review::fingerprint(&tool, &args),
            req,
            tool,
            args,
            reason,
            review: None,
            at: time::rfc3339(now),
            told: false,
        };
        let turn = asker.turn();
        let (again, reviews) = asker.stands(approval.fingerprint);
        // No is no for the rest of the turn: the same again is not asked again.
        if again {
            let why = Why { by: review::By::Retry.word(), reason: "The same was refused earlier in this turn.".into(), rule: None };
            return self.review_denies(asker, &approval, why);
        }
        // A bot whose settings cannot be read is asked about everything.
        let config = registry::load(&self.home, bot).ok();
        // A subagent works where its job says, and goes as far as its job
        // was allowed: never further than its bot.
        let job = match asker {
            Asker::Bot(..) => None,
            Asker::Job(job) => self.store().tasks.find(&job.id).cloned(),
        };
        let cwd = match &job {
            Some(job) => Some(job.working_directory.clone()),
            None => config.as_ref().and_then(|config| config.working_directory.clone()).or_else(|| self.home.bot(bot).ok().map(|paths| paths.dir)),
        };
        let (Some(config), Some(cwd), Ok(places)) = (config, cwd, review::Places::of(&self.home, bot)) else {
            return self.approval_waits(asker, approval);
        };
        let (autonomy, outside) = match (&job, asker) {
            (Some(job), _) => (job.autonomy.unwrap_or(crate::config::Autonomy::Ask), job.outside),
            // Its job is gone from the record: nothing says how far it may go.
            (None, Asker::Job(_)) => (crate::config::Autonomy::Ask, true),
            (None, Asker::Bot(..)) => (config.autonomy, self.store().outside(bot)),
        };
        // What a page said in this turn is somebody else's word too: from
        // then on the turn is asked about like one that began outside (see `browser`).
        let page = !outside && matches!(asker, Asker::Bot(..)) && self.page_seen(bot);
        let outside = outside || page;
        let asked = review::Asked {
            bot,
            tool: &approval.tool,
            args: &approval.args,
            cwd: &cwd,
            places: &places,
            autonomy,
            outside,
            coding,
        };
        let mut verdict = review::decide(&asked, &review::load(&self.home));
        if page && verdict.by == review::By::Outside {
            verdict.reason = super::browser::PAGE_SEEN.into();
        }
        // Whether this is the run of a routine: its own session, a subagent
        // that was started in one, or a turn of the bot that one began or
        // that took one in since it began.
        let in_run = match &job {
            Some(job) => job.in_routine(),
            None => self.routine_turn(bot, turn.as_deref()),
        };
        // A routine runs by itself: what nothing here knows, such as a tool
        // of another server that may send, is not a rule's, the bot's
        // autonomy's or the model's to let through. It has no standing
        // permission for that, so this is looked at before any of them.
        let unknown_in_run = in_run && foreign_tool(&approval.tool) && !approval.tool.starts_with(OWN_TOOLS);
        match verdict.outcome {
            Reviewed::Deny => self.review_denies(asker, &approval, verdict.into()),
            Reviewed::Allow | Reviewed::Review if unknown_in_run => {
                let reason = "A routine runs by itself, and nothing says what this tool of another server does, so it waits for you.".to_owned();
                let why = Why { by: review::By::Fixed.word(), reason, rule: None };
                self.approval_waits(asker, Approval { review: Some(why), ..approval })
            }
            Reviewed::Allow => self.review_allows(asker, &approval, verdict.into()),
            Reviewed::Ask => {
                let approval = Approval { review: Some(verdict.into()), ..approval };
                self.approval_waits(asker, approval)
            }
            Reviewed::Review if reviews >= MAX_REVIEWS => {
                let reason = format!("The safety review looked at {MAX_REVIEWS} things in this turn already, so this waits for you.");
                let why = Why { by: review::By::Reviewer.word(), reason, rule: None };
                self.approval_waits(asker, Approval { review: Some(why), ..approval })
            }
            Reviewed::Review => {
                asker.reviewed();
                let (said, from) = match &job {
                    // The job is its bot's wording, and never the person's own.
                    Some(job) => (vec![job.text.chars().take(MAX_SAID_CHARS).collect()], "another assistant of the person's, which handed this job to a subagent; not the person"),
                    None => self.person_said(bot, turn.as_deref()),
                };
                let request = review::Request::new(said, from, &approval.tool, &approval.args, &cwd);
                let reviewer = self.options.reviewer.clone();
                if reviewer.immediate() {
                    let opinion = reviewer.review(&request);
                    return self.review_said(asker, approval, opinion);
                }
                // Apart, so that no other session waits for the model.
                let (id, sender) = (approval.id.clone(), self.sessions.opinions.sender.lock().unwrap().clone());
                self.sessions.reviewing.lock().unwrap().push(Reviewing { approval, key: asker.key().to_owned(), turn });
                let asked = id.clone();
                let looking = thread::Builder::new().name("nightherd-botd-review".into()).spawn(move || {
                    let opinion = reviewer.review(&request);
                    let _ = sender.send((asked, opinion));
                });
                if let Err(e) = looking {
                    let opinion = Opinion::Ask(format!("The safety review could not run ({e}), so this waits for you."));
                    let _ = self.sessions.opinions.sender.lock().unwrap().send((id, opinion));
                }
            }
        }
    }

    /// Whether the turn `bot` is at is the run of a routine: `turn`, the
    /// message its session names as what began it, is one, or a run's
    /// message was taken into the turn since. A turn that the person began
    /// is no longer only theirs once a routine's run is part of it. Never
    /// called with the store held.
    pub fn routine_turn(&self, bot: &str, turn: Option<&str>) -> bool {
        let began = {
            let store = self.store();
            turn.and_then(|turn| store.get(bot, turn)).is_some_and(|began| store.by_routine(began))
        };
        began || self.turn_now(bot).1
    }

    /// Who asked for this, if its session still runs.
    fn asker_of(&self, approval: &Approval) -> Option<Asker> {
        match &approval.task {
            Some(task) => self.job(task).map(Asker::Job),
            None => self.live(&approval.bot).map(|live| Asker::Bot(approval.bot.clone(), live)),
        }
    }

    /// What the person wrote to the bot lately, the oldest first, for the
    /// reviewing model; or what else began the turn, and whose words those are.
    /// Never what a tool returned or the bot wrote.
    pub(super) fn person_said(&self, bot: &str, turn: Option<&str>) -> (Vec<String>, &'static str) {
        let clip = |text: &str| -> String { text.chars().take(MAX_SAID_CHARS).collect() };
        let store = self.store();
        let began = turn.filter(|turn| validate_message_id(turn).is_ok()).and_then(|turn| store.get(bot, turn));
        // What the person deleted is not shown to anyone again, and has no words left.
        let written = store.messages(bot).iter().rev().filter(|message| message.kind == Kind::Message && !message.deleted);
        let mut said: Vec<String> = written.take(3).map(|message| clip(&message.text)).collect();
        said.reverse();
        let Some(began) = began.filter(|began| !began.deleted) else {
            return (said, "the person");
        };
        match began.kind {
            Kind::Message => (said, "the person"),
            Kind::Choice => {
                said.push(clip(&began.text));
                (said, "the person, who picked an answer to a question of the assistant")
            }
            Kind::Routine => (vec![clip(&began.text)], "a routine that the person set up, running by itself"),
            Kind::Dm | Kind::Question | Kind::Answer | Kind::Room => (vec![clip(&began.text)], "another assistant of the person's, not the person"),
            _ => {
                said.push(clip(&began.text));
                (said, "the person earlier; the last entry is a note from Nightherd that began this turn")
            }
        }
    }

    /// The reviewing model's answer to a request that still waits for it.
    fn review_said(&self, asker: &Asker, approval: Approval, opinion: Opinion) {
        let by = review::By::Reviewer.word();
        match opinion {
            Opinion::Allow(reason) => self.review_allows(asker, &approval, Why { by, reason, rule: None }),
            Opinion::Ask(reason) => {
                let why = Why { by, reason, rule: None };
                self.approval_waits(asker, Approval { review: Some(why), ..approval })
            }
        }
    }

    /// Takes in what the reviewing model said. An answer for a turn or a
    /// session that is over is dropped: nobody waits for it.
    fn opinions_take_in(&self) {
        loop {
            let said = self.sessions.opinions.receiver.lock().unwrap().try_recv();
            let Ok((id, opinion)) = said else { break };
            let waiting = {
                let mut reviewing = self.sessions.reviewing.lock().unwrap();
                let place = reviewing.iter().position(|waiting| waiting.approval.id == id);
                place.map(|place| reviewing.remove(place))
            };
            let Some(Reviewing { approval, key, turn }) = waiting else { continue };
            let Some(asker) = self.asker_of(&approval).filter(|asker| asker.key() == key) else { continue };
            if asker.turn() == turn {
                self.review_said(&asker, approval, opinion);
            }
        }
    }

    /// The review lets a request through: the harness goes on, and the record says why.
    fn review_allows(&self, asker: &Asker, approval: &Approval, why: Why) {
        if let Err(e) = asker.session().decide(&approval.req, Decision::Allow) {
            eprintln!("nightherd-botd: cannot allow {} {}: {e}", asker.bot(), approval.tool);
            return;
        }
        self.review_noted(approval, &why, "allowed");
    }

    /// The review refuses a request: the harness is told why, and not to try another way.
    fn review_denies(&self, asker: &Asker, approval: &Approval, why: Why) {
        let whom = if approval.task.is_some() { "say in your report what you need" } else { "tell the person what you need" };
        let reason = format!("{} Do not try to get the same done another way; {whom}.", why.reason);
        if let Err(e) = asker.session().decide(&approval.req, Decision::Deny { reason: Some(reason) }) {
            eprintln!("nightherd-botd: cannot refuse {} {}: {e}", asker.bot(), approval.tool);
            return;
        }
        asker.refused(approval.fingerprint);
        self.review_noted(approval, &why, "denied");
    }

    fn review_noted(&self, approval: &Approval, why: &Why, outcome: &str) {
        let whose = approval.task.as_ref().map(|task| format!("subagent {task}: ")).unwrap_or_default();
        let summary = format!("{whose}{}: {} ({}: {})", approval.tool, asked_for(approval), why.by, why.reason);
        self.audited(crate::audit::DAEMON, Some(&approval.bot), "review", summary, outcome);
    }

    /// A request waits for the person: a card in the chat, with why the
    /// review passed it on. A subagent's is a card in the chat of its bot,
    /// which says whose it is.
    fn approval_waits(&self, asker: &Asker, approval: Approval) {
        let bot = asker.bot();
        if let Some(why) = &approval.review {
            self.review_noted(&approval, why, "asked");
        }
        // A card in the chat: all that it asks for, as far as that can be shown.
        let (args, cut) = clip_value(&approval.args, MAX_APPROVAL_BYTES);
        let mut body = json!({ "tool": approval.tool, "args": args, "reason": approval.reason, "state": "pending" });
        if let Some(why) = &approval.review {
            body["review"] = json!(why);
        }
        if cut {
            body["args_clipped"] = json!(true);
        }
        if let (Some(task), Some(title)) = (&approval.task, &approval.subagent) {
            body["subagent"] = json!({ "id": task, "title": title });
        }
        let new = NewEntry {
            id: Some(approval.id.clone()),
            author: match &approval.task {
                Some(task) => format!("task:{task}"),
                None => bot_conv(bot),
            },
            kind: EntryKind::Approval,
            turn: match asker {
                Asker::Bot(..) => asker.turn(),
                Asker::Job(_) => None,
            },
            reply_to: None,
            body,
        };
        self.sessions.approvals.lock().unwrap().push(approval);
        self.chat_add(bot, new);
        match asker {
            // Said here as well: the harness said so while the review still looked.
            Asker::Bot(_, live) => {
                if live.session.status() == SessionStatus::Waiting {
                    self.status_changed(bot, json!({ "status": word(SessionStatus::Waiting), "source": "reported" }));
                }
            }
            // Its bot goes on meanwhile: the job is what waits.
            Asker::Job(job) => self.job_waits(&job.id),
        }
    }

    /// Whether all that the bot's harness waits for is the safety review.
    fn only_reviewed(&self, bot: &str) -> bool {
        let own = |approval: &Approval| approval.bot == bot && approval.task.is_none();
        let reviewing = self.sessions.reviewing.lock().unwrap().iter().any(|waiting| own(&waiting.approval));
        reviewing && !self.sessions.approvals.lock().unwrap().iter().any(own)
    }

    /// Nobody waits for the person's word on the bot's tools any more: what
    /// was not decided shows as expired.
    fn approvals_expire(&self, bot: &str) {
        // Not what its subagents ask: those go on when its turn ends.
        self.approvals_drop(|approval| approval.bot == bot && approval.task.is_none());
    }

    /// The same for what a subagent asked, once its job is over.
    pub(super) fn job_approvals_expire(&self, task: &str) {
        self.approvals_drop(|approval| approval.task.as_deref() == Some(task));
    }

    fn approvals_drop(&self, fits: impl Fn(&Approval) -> bool) {
        let expired: Vec<Approval> = {
            let mut approvals = self.sessions.approvals.lock().unwrap();
            let (expired, waiting) = std::mem::take(&mut *approvals).into_iter().partition(|approval| fits(approval));
            *approvals = waiting;
            expired
        };
        // What the reviewing model still looks at has nobody to answer to.
        self.sessions.reviewing.lock().unwrap().retain(|waiting| !fits(&waiting.approval));
        for approval in expired {
            self.chat_update(&approval.bot, &approval.id, json!({ "state": "expired" }));
        }
    }

    /// How many requests of a subagent wait for the person.
    pub(super) fn job_approvals(&self, task: &str) -> usize {
        let approvals = self.sessions.approvals.lock().unwrap();
        approvals.iter().filter(|approval| approval.task.as_deref() == Some(task)).count()
    }

    /// The ids of what waits for the person's word on the bot's tools.
    pub(super) fn approval_ids(&self, bot: &str) -> Vec<String> {
        let approvals = self.sessions.approvals.lock().unwrap();
        // Also what its subagents ask: their cards are in its chat.
        let waiting = approvals.iter().filter(|approval| approval.bot == bot);
        waiting.map(|approval| approval.id.clone()).collect()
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
        // While it works for another bot, the person sees it where that work began, too.
        let relay = self.works_for(bot);
        let asked = checked_questions(questions).and_then(|asked| {
            let mut store = self.store();
            let mut ids = Vec::new();
            // All of them or none.
            for (n, (question, choice)) in asked.into_iter().enumerate() {
                let id = Some(format!("asked-{}-{n}", hash(&format!("{}{req}", live.key))));
                let (id, _) = match &relay {
                    Some(conv) => store.ask_relayed(bot, conv, id, &question, choice, self.now())?,
                    None => store.ask(bot, id, &question, choice, self.now())?,
                };
                ids.push(id);
            }
            let shown: Vec<Message> = store.open(bot).filter(|m| ids.contains(&m.message_id)).cloned().collect();
            drop(store);
            for asked in &shown {
                if let Some(conv) = &asked.relayed_to {
                    self.relay_shown(bot, conv, asked);
                }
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
        let mut waiting = {
            let approvals = self.sessions.approvals.lock().unwrap();
            let waiting: Vec<_> = approvals
                .iter()
                .filter(|approval| bots.contains(&approval.bot))
                .collect();
            to_json(&waiting)?
        };
        // And what bots ask in their terminals, as far as their programs say so.
        let asked = params.has("bot");
        if let Some(waiting) = waiting.as_array_mut() {
            // What a bot wants of a connected app waits the same way.
            waiting.extend(self.connector_approvals(&bots));
            waiting.extend(self.terminal_approvals(&bots, asked));
        }
        Ok(json!({ "approvals": waiting }))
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
        let outcome = if allow { "allowed" } else { "denied" };
        if let Some(bot) = id.strip_prefix(super::terminals::TERMINAL_APPROVAL) {
            let decided = self.terminal_decide(bot, allow)?;
            let asked = decided["approval"]["reason"].as_str().unwrap_or("what it asks in its terminal");
            self.audited(crate::audit::PERSON, Some(bot), "approval", format!("in its terminal: {asked}"), outcome);
            return Ok(decided);
        }
        if let Some(decided) = self.connector_decide(&id, allow, reason.clone()) {
            return decided;
        }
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
        let asker = self.asker_of(&approval).ok_or_else(gone)?;
        let decision = if allow {
            Decision::Allow
        } else {
            Decision::Deny { reason }
        };
        let denied = match &decision {
            Decision::Deny { reason } => reason.clone(),
            _ => None,
        };
        match asker.session().decide(&approval.req, decision) {
            Ok(()) => {
                // No is no for the rest of the turn: see `approval_asked`.
                if !allow {
                    asker.refused(approval.fingerprint);
                }
                if let Asker::Job(job) = &asker {
                    self.job_waits(&job.id);
                }
                let state = if allow { "allowed" } else { "denied" };
                let mut patch = json!({ "state": state });
                if let Some(reason) = denied {
                    patch["denied_because"] = json!(reason);
                }
                self.chat_update(&approval.bot, &approval.id, patch);
                let whose = approval.task.as_ref().map(|task| format!("subagent {task}: ")).unwrap_or_default();
                self.audited(crate::audit::PERSON, Some(&approval.bot), "approval", format!("{whose}{}: {}", approval.tool, about(&approval)), outcome);
                Ok(json!({ "approval": to_json(&approval)?, "allowed": allow }))
            }
            Err(HarnessError::NotWaiting(_)) => {
                self.chat_update(&approval.bot, &approval.id, json!({ "state": "expired" }));
                Err(gone())
            }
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
            let mut waits = json!({ "kind": "approval", "id": approval.id, "bot": approval.bot, "title": approval.tool, "text": about(approval), "at": approval.at });
            if let (Some(task), Some(title)) = (&approval.task, &approval.subagent) {
                waits["subagent"] = json!({ "id": task, "title": title });
            }
            waits
        });
        let mut waiting: Vec<_> = waiting.collect();
        drop(approvals);
        waiting.extend(self.connector_approvals_waiting());
        waiting
    }

    /// Those that the person was not told of yet, each with its id for [`Self::approval_told`].
    pub(super) fn approval_notices(&self) -> Vec<(String, Value)> {
        let approvals = self.sessions.approvals.lock().unwrap();
        let untold = approvals.iter().filter(|approval| !approval.told).filter_map(|approval| {
            let config = registry::load(&self.home, &approval.bot).ok()?;
            let who = match &approval.subagent {
                Some(title) => format!("Its subagent \"{title}\" wants"),
                None => "It wants".to_owned(),
            };
            let text = format!("{who} to use {}, and waits for you: {}", approval.tool, about(approval));
            let notice = json!({ "kind": "asks", "bot": config.id, "name": config.name, "text": text, "approval": approval.id });
            Some((format!("{APPROVAL}{}", approval.id), notice))
        });
        let mut untold: Vec<_> = untold.collect();
        drop(approvals);
        untold.extend(self.connector_approval_notices());
        // A browser that was handed over waits for the person the same way.
        untold.extend(self.handover_notices());
        untold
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
        self.connector_approval_told(id);
        self.handover_told(id);
    }
}

/// What a request is for, without the harness's own words about it.
fn asked_for(approval: &Approval) -> String {
    match &approval.args {
        Value::Null => String::new(),
        Value::String(text) => preview(text),
        args => match args["command"].as_str() {
            Some(command) => preview(command),
            None => preview(&args.to_string()),
        },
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

/// A tool of an MCP server that is not the daemon's own.
fn foreign_tool(tool: &str) -> bool {
    let name = tool.to_lowercase();
    name.starts_with("mcp__") || name.starts_with("mcp:")
}
