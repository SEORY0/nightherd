//! Everything a request can do, and the delivery loop. The daemon owns one
//! [`Service`]; without a daemon the CLI opens its own for one command. The
//! store's lock keeps the two from ever running at once.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::VERSION;
use crate::awake;
use crate::changes::Subject;
use crate::channels::Messenger;
use crate::channels::store::Reader;
use crate::config::{Autonomy, BotConfig, CODING_AGENTS, CONFIG_VERSION, Driver, RESERVED_LABELS};
use crate::context;
use crate::core::{BOT_LABEL, CoreClient, CoreError, Launch, SEEN_LABEL, Status, TASK_LABEL, Terminal, is_bare_shell};
use crate::harness;
use crate::ipc::{Endpoint, Peer, Request, Response};
use crate::library;
use crate::paths::BotHome;
use crate::registry;
use crate::replies;
use crate::rooms::{NewRoomMessage, Room, RoomMessage, Target, delivery_key};
use crate::routines::{RoutineState, RunState};
use crate::settings::{KeepAwake, Settings, shares};
use crate::shell::quoted;
use crate::store::{
    Event, Kind, MAX_SESSION_TEXT_BYTES, Message, NewMessage, NewReply, State,
    MAX_TEXT_BYTES, Store, Trail, Turn, mark, new_message_id, preview, validate_attached,
    validate_message_id,
};
use crate::tasks;
use crate::prompt::turn::{self, TurnContext};
use crate::time;
use crate::work;

mod assistant;
mod attachments;
mod browser;
mod channels;
mod chat;
mod choices;
mod cloud;
mod collab;
mod connectors;
mod signin;
mod drafts;
mod identity;
mod jobs;
mod knowledge;
mod maintenance;
mod observe;
mod memory;
mod overview;
mod questions;
mod remote;
mod review;
mod rich;
mod routines;
mod safety;
mod search;
mod sessions;
mod stops;
mod subagents;
mod summaries;
mod terminals;
mod upkeep;

use channels::{Lines, Turned};
use questions::Asking;
pub use terminals::TerminalTimes;
use routines::{Known, Watching};

pub use channels::MakeAdapter;
pub use sessions::{INTERRUPTED, SESSION_CALLER, SESSION_VARIABLE};

/// The sender of messages from the daemon itself. No bot can have this name:
/// it is not a valid id.
pub const HERDR: &str = "[nightherd]";
/// The sender of messages that come from the person.
pub const USER: &str = crate::mentions::USER;
/// What `bot.create` and `bot.update` take.
const SETTINGS: [&str; 17] = [
    "id",
    "name",
    "harness",
    "driver",
    "command",
    "model",
    "autonomy",
    "working_directory",
    "labels",
    "memory_updates",
    "reflect_every",
    "about",
    "color",
    "shape",
    "packs",
    "reply_tools",
    "caller",
];
const DEFAULT_HISTORY: usize = 100;
const PROBE_INTERVAL: Duration = Duration::from_secs(60);
/// How often it looks whether something works, and how long the machine then stays awake.
const AWAKE_LOOK_MS: u64 = 15_000;
const AWAKE_REST_MS: u64 = 90_000;
/// How often the work that waits for a model is looked at: summaries,
/// memory upkeep, and the vectors of the search.
const BACKGROUND_LOOK_MS: u64 = 60_000;
/// How long a message of the person to a bot at work waits for a delivery to
/// that bot which is under way, before it is left to the daemon's next look.
const STEER_WAIT: Duration = Duration::from_secs(8);

/// When to try again after a failed attempt.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    /// After the first failure; doubles with each one.
    pub base_ms: u64,
    pub max_ms: u64,
    /// After core refused without typing anything.
    pub defer_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_ms: 2_000,
            max_ms: 60_000,
            defer_ms: 5_000,
        }
    }
}

impl RetryPolicy {
    fn backoff(&self, attempts: u32) -> u64 {
        let factor = 1u64 << attempts.saturating_sub(1).min(20);
        self.base_ms.saturating_mul(factor).min(self.max_ms)
    }
}

type Clock = Box<dyn Fn() -> u64 + Send + Sync>;

pub struct ServiceOptions {
    pub retry: RetryPolicy,
    pub flush_interval: Duration,
    /// Epoch milliseconds.
    pub clock: Clock,
    /// How long to wait for another process to let go of the store.
    pub lock_wait: Duration,
    /// How long a request waits for deliveries under way. Longer than one
    /// `hc send` can take, and shorter than clients wait for the answer.
    pub delivery_wait: Duration,
    /// Shows a title and a text on the person's screen while no window of the app does.
    pub notify: Option<Notify>,
    /// Makes what speaks a messenger's protocol.
    pub adapter: MakeAdapter,
    /// Keeps the machine from falling asleep, or no longer.
    pub awake: Option<Hold>,
    /// Whether work for a repository with this remote can go to the cloud.
    pub cloud_remote: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// Whether everybody can read the repository of such a remote: work for a
    /// public one does not go to the cloud unless the person named it.
    pub cloud_visibility: Box<dyn Fn(&str) -> crate::cloud::Visibility + Send + Sync>,
    /// Whether this process keeps sessions for the bots that run without a
    /// terminal. A command that stands in for the daemon does not: they would
    /// end with it.
    pub sessions: bool,
    /// The harnesses there are, and the files of the person's own that cannot be
    /// used. Tests put stand-ins here.
    pub harnesses: Harnesses,
    /// What the processes of such sessions get on top of the daemon's environment.
    pub session_env: BTreeMap<String, String>,
    /// After how long without work a session is closed.
    pub session_idle: Duration,
    /// How long a delivery waits for the harness to say that it has the message.
    /// It is delivered whenever that comes.
    pub accept_wait: Duration,
    /// How long things take with a program in a terminal.
    pub terminal: TerminalTimes,
    /// Where the vault keeps its secrets. The file unless said otherwise, so
    /// that nothing which opens a service by the way, such as a test, ever
    /// reaches into the keychain of whoever runs it. The daemon and the
    /// commands say `Auto`.
    pub vault: crate::vault::Choice,
    /// The model that looks at what the fixed rules of the safety review are
    /// not sure of (see `review`). One that only asks the person unless said
    /// otherwise, so that nothing which opens a service by the way, such as a
    /// test, ever calls a model. The daemon that serves says which.
    pub reviewer: Arc<dyn crate::review::Reviewer>,
    /// The model that writes summaries of conversations and looks back at
    /// turns for what is worth remembering (see `summaries`). Nobody unless
    /// said otherwise, so that nothing which opens a service by the way,
    /// such as a test, ever calls a model. The daemon that serves says which.
    pub scribe: Arc<dyn crate::summaries::Scribe>,
    /// The model for the search by meaning, in place of the one in the
    /// person's settings. Tests put a stand-in here.
    pub embedder: Option<Arc<dyn crate::search::embed::Embedder>>,
    /// How long a call of a connector's tool waits for the person's word
    /// before the bot is told that it still waits. Shorter than harnesses
    /// and shells wait for a tool.
    pub connector_wait: Duration,
    /// The time and size limits for the servers of connectors.
    pub connector_limits: crate::connectors::mcp::Limits,
    /// After how long without a call the server of a connector is ended.
    pub connector_idle: Duration,
    /// Other places for the built-in connectors than the real ones: stand-ins
    /// on this machine, for tests (see `connectors::builtin`).
    pub connector_endpoints: Arc<crate::connectors::builtin::Overrides>,
    /// How the bots' browsers are run: which Chrome, and whether with a window.
    pub browser: crate::browser::BrowserOptions,
    /// When the logs of conversations are compacted, and what is left of them.
    pub compact: crate::compact::Policy,
}

pub type Harnesses = Box<
    dyn Fn(&BotHome) -> io::Result<(Vec<harness::registry::Harness>, Vec<registry::Problem>)>
        + Send
        + Sync,
>;

/// Told the same thing again and again.
pub type Hold = Box<dyn Fn(bool) -> io::Result<()> + Send + Sync>;

/// Fails when this machine has no way to.
pub type Notify = Box<dyn Fn(&str, &str) -> io::Result<()> + Send + Sync>;

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            flush_interval: Duration::from_secs(2),
            clock: Box::new(time::now_ms),
            lock_wait: Duration::from_secs(5),
            delivery_wait: Duration::from_secs(120),
            notify: None,
            adapter: Box::new(Messenger::adapter),
            awake: None,
            cloud_remote: Box::new(crate::cloud::on_github),
            cloud_visibility: Box::new(crate::cloud::visibility),
            sessions: true,
            harnesses: Box::new(harness::registry::list),
            session_env: BTreeMap::new(),
            session_idle: Duration::from_secs(30 * 60),
            accept_wait: Duration::from_secs(5),
            terminal: TerminalTimes::default(),
            vault: crate::vault::Choice::Only(crate::vault::Backend::File),
            reviewer: Arc::new(crate::review::AskOnly),
            scribe: Arc::new(crate::summaries::Nobody),
            embedder: None,
            connector_wait: Duration::from_secs(90),
            connector_limits: crate::connectors::mcp::Limits::default(),
            connector_idle: Duration::from_secs(10 * 60),
            connector_endpoints: Arc::new(crate::connectors::builtin::overrides_from_env()),
            browser: crate::browser::BrowserOptions::default(),
            compact: crate::compact::Policy::default(),
        }
    }
}

/// An error with a stable code for programs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceError {
    pub code: &'static str,
    pub message: String,
}

impl ServiceError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<io::Error> for ServiceError {
    fn from(error: io::Error) -> Self {
        let code = match error.kind() {
            io::ErrorKind::InvalidInput => "invalid",
            io::ErrorKind::NotFound => "not_found",
            io::ErrorKind::AlreadyExists => "already_exists",
            io::ErrorKind::InvalidData => "bad_data",
            io::ErrorKind::ResourceBusy => "busy",
            io::ErrorKind::PermissionDenied if error.raw_os_error().is_none() => "refused",
            // See `changes`: the file is not what it was.
            io::ErrorKind::StaleNetworkFileHandle if error.raw_os_error().is_none() => "conflict",
            _ => "io",
        };
        Self::new(code, error.to_string())
    }
}

impl From<CoreError> for ServiceError {
    fn from(error: CoreError) -> Self {
        let code = match error {
            CoreError::Unavailable(_) => "core_unavailable",
            CoreError::NotReady(_) => "not_ready",
            CoreError::Failed(_) => "core_failed",
        };
        Self::new(code, error.to_string())
    }
}

type Reply = Result<Value, ServiceError>;

/// What one look at a bot's queue did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Delivered,
    /// A session without a terminal was given the message, and has yet to say
    /// that it has it.
    Handed,
    /// Nothing queued.
    Empty,
    /// A delivery to this bot is still under way.
    Busy,
    /// The next message waits out a backoff.
    Waiting,
    /// The bot's terminal is not idle or done.
    NotReady,
    /// The bot had no terminal; one was started and has to become idle first.
    Starting,
    CoreUnavailable,
    /// This attempt failed; the message says whether another follows.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Flushed {
    pub bot: String,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Terminal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Flushed {
    fn new(bot: &str, outcome: Outcome) -> Self {
        Self {
            bot: bot.to_owned(),
            outcome,
            message_id: None,
            terminal: None,
            error: None,
        }
    }
}

pub struct Service {
    home: BotHome,
    store: Mutex<Store>,
    core: Arc<dyn CoreClient>,
    options: ServiceOptions,
    /// Bots a delivery is under way for.
    flushing: Slots,
    /// Bots whose message goes to them now, not at the next look.
    hurried: Mutex<HashSet<String>>,
    /// Held from looking for a bot's terminal to starting one, so two callers never start two.
    launching: Mutex<()>,
    /// Subagents a step is under way for.
    tending: Slots,
    /// Subagents and routines that seem over without a report: how, and since when.
    since: Mutex<HashMap<String, (&'static str, u64)>>,
    /// When it last looked on GitHub for the report of a job.
    cloud_looks: Mutex<HashMap<String, u64>>,
    /// The last word on core, for `status`, which must answer at once.
    core_health: Mutex<Value>,
    /// What core's events said of the terminals.
    terminals: Mutex<HashMap<String, Known>>,
    /// Bots and subagents that ask the person something. Never held while waiting for the store.
    asking: Mutex<Asking>,
    /// Since when nobody follows them, or that somebody does.
    watching: Mutex<Watching>,
    /// Until when a window of the app says what there is to say.
    window_until_ms: AtomicU64,
    /// When to look again whether something works, and until when that counts.
    look_awake_ms: AtomicU64,
    awake_until_ms: AtomicU64,
    awake_failed: AtomicBool,
    lines: Lines,
    turned: Turned,
    /// What was found of messages that came while the daemon was off.
    caught: channels::Caught,
    behind: channels::Behind,
    /// The bots that run without a terminal.
    sessions: sessions::Sessions,
    /// The subagents that do.
    jobs: jobs::Jobs,
    /// What the daemon follows of the bots that run in a terminal.
    terminal_state: terminals::Terminals,
    /// This program, for the commands that prompts tell bots to run. Asked for
    /// once: after an update Linux says the running file is deleted.
    program: String,
    /// Itself, once a daemon serves it: what answers at the endpoints of its sessions.
    me: OnceLock<Weak<Service>>,
    /// When the record of work was last tidied.
    work_looked_ms: AtomicU64,
    /// What the chats show, and what happens there while it happens. Both are
    /// the store's own, held here too so that neither needs the store's lock.
    timeline: Arc<crate::timeline::Timeline>,
    events: Arc<crate::events::Events>,
    chat: chat::Chat,
    /// What each bot put into its chat in its turn, for the limits of `attach` and `say`.
    shown: attachments::Shown,
    /// What bots are still to be told of edits, deletions and reactions.
    rich: rich::Rich,
    /// What was decided, changed and refused.
    audit: crate::audit::Audit,
    /// Where secrets are kept.
    vault: crate::vault::Vault,
    /// The index over memory and the chats (see `search`).
    search: crate::search::Search,
    /// The conversations in which a background job found nothing to do, as
    /// their files were then (see `Service::looked`).
    looked: Mutex<HashMap<String, (u64, Option<std::time::SystemTime>)>>,
    /// Whether the background work is under way, and when it was last begun.
    background: AtomicBool,
    background_looked_ms: AtomicU64,
    /// How many times a fact was forgotten since the daemon started: what
    /// memory upkeep looks at to see that nothing was while it read.
    forgets: AtomicU64,
    /// Held while `upkeep.json` is read, changed and written.
    upkeep_marks: Mutex<()>,
    /// The servers of the connectors, and the calls that wait for the person.
    connectors: connectors::Connectors,
    /// What bots do together: rooms they skip, mentions of the person, and
    /// questions that show where the work began.
    collab: collab::Collab,
    /// What came from outside for the routines that wait for it.
    outside: routines::Outside,
    /// The gateway for the person's other devices, while it runs.
    remote: remote::Remote,
    /// The bots' browsers, each a Chrome of its own (see `browser`). They
    /// end with this.
    browser: crate::browser::BrowserManager,
    /// In which turn a bot took a page in, and the handovers under way.
    browsing: browser::Browsing,
    /// When the logs are next looked at for compacting (see `maintenance`). 0 before the first look.
    maintenance_due_ms: AtomicU64,
    /// That is under way.
    maintaining: AtomicBool,
    /// When this was opened, for how long the daemon has run (see `doctor`).
    opened_ms: u64,
}

impl Service {
    pub fn open(
        home: &BotHome,
        core: Arc<dyn CoreClient>,
        options: ServiceOptions,
    ) -> io::Result<Self> {
        home.ensure()?;
        let deadline = Instant::now() + options.lock_wait;
        let store = loop {
            if let Some(store) = Store::try_open(home, (options.clock)())? {
                break store;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    format!("another nightherd-botd is using {}", home.root().display()),
                ));
            }
            thread::sleep(Duration::from_millis(20));
        };
        registry::write_index(home)?;
        let program = std::env::current_exe().map(|exe| exe.to_string_lossy().into_owned());
        let timeline = store.timeline.clone();
        let events = timeline.events().clone();
        let vault = crate::vault::Vault::new(home, options.vault);
        let browser = crate::browser::BrowserManager::new(home, options.browser.clone());
        let service = Self {
            opened_ms: (options.clock)(),
            browser,
            browsing: browser::Browsing::default(),
            maintenance_due_ms: AtomicU64::new(0),
            maintaining: AtomicBool::new(false),
            audit: crate::audit::Audit::new(home),
            vault,
            home: home.clone(),
            store: Mutex::new(store),
            core,
            options,
            flushing: Slots::default(),
            hurried: Mutex::default(),
            launching: Mutex::default(),
            tending: Slots::default(),
            since: Mutex::default(),
            cloud_looks: Mutex::default(),
            core_health: Mutex::new(json!({ "state": "unknown" })),
            terminals: Mutex::default(),
            asking: Mutex::default(),
            watching: Mutex::default(),
            window_until_ms: AtomicU64::new(0),
            look_awake_ms: AtomicU64::new(0),
            awake_until_ms: AtomicU64::new(0),
            awake_failed: AtomicBool::new(false),
            lines: Lines::default(),
            turned: Turned::default(),
            caught: channels::Caught::default(),
            behind: channels::Behind::default(),
            sessions: sessions::Sessions::default(),
            jobs: jobs::Jobs::default(),
            terminal_state: terminals::Terminals::default(),
            program: program.unwrap_or_else(|_| "nightherd-botd".into()),
            me: OnceLock::new(),
            work_looked_ms: AtomicU64::new(0),
            timeline,
            events,
            chat: chat::Chat::default(),
            shown: attachments::Shown::default(),
            rich: rich::Rich::default(),
            search: crate::search::Search::new(home),
            looked: Mutex::default(),
            background: AtomicBool::new(false),
            background_looked_ms: AtomicU64::new(0),
            forgets: AtomicU64::new(0),
            upkeep_marks: Mutex::default(),
            connectors: connectors::Connectors::default(),
            collab: collab::Collab::load(home),
            outside: routines::Outside::default(),
            remote: remote::Remote::default(),
        };
        // Deliveries of room messages that a crash kept from being queued.
        {
            let mut store = service.store();
            for (room, message, bot) in store.rooms.unrouted() {
                service.route(&mut store, &room, &message, &bot)?;
            }
        }
        service.safety_recover();
        service.autonomy_recover();
        service.memory_recover();
        service.packs_recover();
        service.sessions_recover();
        service.jobs_recover();
        service.stops_recover();
        service.browser_recover();
        Ok(service)
    }

    pub fn home(&self) -> &BotHome {
        &self.home
    }

    fn now(&self) -> u64 {
        (self.options.clock)()
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap()
    }

    /// Says that a daemon serves this one. From then on each session it opens
    /// has an endpoint of its own, where what arrives is the session's bot.
    pub fn served(self: &Arc<Self>) {
        // Endpoints of sessions that a daemon before this one could not remove.
        let _ = std::fs::remove_dir_all(self.home.state_dir().join("ep"));
        let _ = self.me.set(Arc::downgrade(self));
    }

    /// Everything the request asks for is done when this returns. For a caller
    /// in this process: who asks is what the request says of itself.
    pub fn handle(&self, request: &Request) -> Response {
        self.handle_from(request, &Peer::Local)
    }

    /// The same for a request that came in from `peer`.
    pub fn handle_from(&self, request: &Request, peer: &Peer) -> Response {
        match self.bound(request, peer) {
            Ok(request) => respond(self.dispatch(&request, peer)),
            Err(e) => respond(Err(e)),
        }
    }

    /// For the daemon, which outlives the request: the answer to a flush does
    /// not wait for slow deliveries.
    pub fn handle_served(self: &Arc<Self>, request: &Request) -> Response {
        self.handle_served_from(request, &Peer::Local)
    }

    pub fn handle_served_from(self: &Arc<Self>, request: &Request, peer: &Peer) -> Response {
        match request.op.as_str() {
            "queue.flush" if !matches!(peer, Peer::Session { .. }) => {
                respond(self.queue_flush_served(Params(&request.params, peer)))
            }
            _ => self.handle_from(request, peer),
        }
    }

    fn dispatch(&self, request: &Request, peer: &Peer) -> Reply {
        let params = Params(&request.params, peer);
        // What the sessions said meanwhile is known before anything is answered.
        self.pump();
        identity::answering(&request.op);
        self.acts_as_itself(&request.op, &params)?;
        match request.op.as_str() {
            "ping" => Ok(json!({ "pong": true })),
            "status" => self.status(),
            "overview" => self.overview(params),
            "activity" => self.activity(params),
            "settings.show" => params.only(&[]).and_then(|()| Ok(json!({ "settings": self.settings_json()? }))),
            "settings.update" => self.settings_update(params),
            "maintenance.compact" => self.maintenance_compact(params),
            "doctor.run" => self.doctor_run(params),
            "metrics.summary" => self.metrics_summary(params),
            "bot.create" => self.bot_create(params),
            "bot.list" => self.bot_list(),
            "bot.show" => self.bot_show(params),
            "bot.update" => self.bot_update(params),
            "bot.delete" => self.bot_delete(params),
            "bot.status" => self.bot_status(params),
            "bot.start" => self.bot_start(params),
            "bot.stop" => self.bot_stop(params),
            "bot.interrupt" => self.bot_interrupt(params),
            "bot.reply" => self.bot_reply(params),
            "whoami" => self.whoami(params),
            "bot.prompt" => self.bot_prompt(params),
            "message.send" => self.message_send(params),
            "dm" => self.dm(params),
            "context.show" => self.context_show(params),
            "soul.show" => self.page_show(params, Subject::Soul),
            "soul.write" => self.page_write(params, Subject::Soul),
            "memory.show" => self.memory_show(params),
            "memory.write" => self.memory_write(params),
            "memory.propose" => self.memory_propose(params),
            "know.save" => self.know_save(params),
            "know.correct" => self.know_correct(params),
            "know.forget" => self.know_forget(params),
            "know.history" => self.know_history(params),
            "know.list" => self.know_list(params),
            "know.accept" => self.know_accept(params),
            "search" => self.search(params),
            "embedder.status" => self.embedder_status(params),
            "summary.list" => self.summary_list(params),
            "skill.list" => self.skill_list(params),
            "skill.show" => self.skill_show(params),
            "skill.write" => self.skill_write(params),
            "skill.propose" => self.skill_propose(params),
            "skill.delete" => self.skill_delete(params),
            "skill.share" => self.skill_share(params),
            "skill.shared.list" => self.shared_skill_list(params),
            "skill.shared.show" => self.shared_skill_show(params),
            "skill.shared.write" => self.shared_skill_write(params),
            "skill.shared.delete" => self.shared_skill_delete(params),
            "harness.list" => self.harness_list(params),
            "library.list" => self.library_list(params),
            "library.show" => self.library_show(params),
            "change.list" => self.change_list(params),
            "change.show" => self.change_show(params),
            "change.approve" => self.change_approve(params),
            "change.reject" => self.change_reject(params),
            "change.undo" => self.change_undo(params),
            "task.start" => self.task_start(params),
            "task.list" => self.task_list(params),
            "task.show" => self.task_show(params),
            "task.stop" => self.task_stop(params),
            "task.report" => self.task_report(params),
            "task.hand_over" => self.task_hand_over(params),
            "task.handed_over" => self.task_handed_over(params),
            "routine.create" => self.routine_create(params),
            "routine.propose" => self.routine_propose(params),
            "routine.list" => self.routine_list(params),
            "routine.show" => self.routine_show(params),
            "routine.update" => self.routine_update(params),
            "routine.change" => self.routine_change(params),
            "trigger.list" => self.trigger_list(params),
            "trigger.emit" => self.trigger_emit(params),
            "routine.approve" => self.routine_approve(params),
            "routine.pause" => self.routine_pause(params),
            "routine.resume" => self.routine_resume(params),
            "routine.delete" => self.routine_delete(params),
            "routine.run" => self.routine_run(params),
            "routine.stop" => self.routine_stop(params),
            "routine.preview" => self.routine_preview(params),
            "routine.notices" => self.routine_notices(params),
            // Whether the caller is somebody who may change what is the person's.
            "person.may" => params.only(&[]).and_then(|()| self.person_only(&params)).map(|()| json!({})),
            "channel.connect" => self.channel_connect(params),
            "channel.disconnect" => self.channel_disconnect(params),
            "channel.link" => self.channel_link(params),
            "channel.allow" => self.channel_allow(params),
            "channel.link_update" => self.channel_link_update(params),
            "channel.catch_up" => self.channel_catch_up(params),
            "channel.unlink" => self.channel_unlink(params),
            "channel.list" => self.channel_list(params),
            "channel.links" => self.channel_links(params),
            "channel.send" => self.channel_send(params),
            "channel.outbox" => self.channel_outbox(params),
            "channel.approve" => self.channel_approve(params),
            "channel.reject" => self.channel_reject(params),
            "choice.ask" => self.choice_ask(params),
            "choice.list" => self.choice_list(params),
            "choice.answer" => self.choice_answer(params),
            "choice.skip" => self.choice_skip(params),
            "approval.list" => self.approval_list(params),
            "approval.decide" => self.approval_decide(params),
            "draft.create" => self.draft_create(params),
            "draft.list" => self.draft_list(params),
            "draft.show" => self.draft_show(params),
            "draft.edit" => self.draft_edit(params),
            "draft.send" => self.draft_send(params),
            "draft.done" => self.draft_done(params),
            "draft.discard" => self.draft_discard(params),
            "audit.list" => self.audit_list(params),
            "vault.list" => self.vault_list(params),
            "vault.note" => self.vault_note(params),
            "vault.delete" => self.vault_delete(params),
            "review.rules" => self.review_rules(params),
            "review.add" => self.review_add(params),
            "review.remove" => self.review_remove(params),
            "connector.list" => self.connector_list(params),
            "connector.show" => self.connector_show(params),
            "connector.add" => self.connector_add(params),
            "connector.remove" => self.connector_remove(params),
            "connector.connect" => self.connector_connect(params),
            "connector.disconnect" => self.connector_disconnect(params),
            "connector.tools" => self.connector_tools(params),
            "connector.grade" => self.connector_grade(params),
            "connector.enable" => self.connector_enable(params, true),
            "connector.disable" => self.connector_enable(params, false),
            "connector.call" => self.connector_call(params),
            "connector.signin" => self.connector_signin(params),
            "connector.signin.status" => self.connector_signin_status(params),
            "connector.signin.cancel" => self.connector_signin_cancel(params),
            "connector.offer" => self.connector_offer(params),
            "connector.find" => self.connector_find(params),
            "connector.ask" => self.connector_ask(params),
            "connector.use" => self.connector_use(params),
            "queue.list" => self.queue_list(params),
            "queue.flush" => self.queue_flush(params),
            "history.list" => self.history_list(params),
            "events.since" => self.events_since(params),
            "timeline.list" => self.timeline_list(params),
            "timeline.seen" => self.timeline_seen(params),
            "turn.continue" => self.turn_continue(params),
            "tool.note" => self.tool_note(params),
            "blob.add" => self.blob_add(params),
            "blob.get" => self.blob_get(params),
            "blob.view" => self.blob_view(params),
            "blob.open" => self.blob_open(params),
            "chat.attach" => self.chat_attach(params),
            "chat.say" => self.chat_say(params),
            "chat.card" => self.chat_card(params),
            "chat.react" => self.chat_react(params),
            "reaction.set" => self.reaction_set(params),
            "message.edit" => self.message_edit(params),
            "message.delete" => self.message_delete(params),
            "room.create" => self.room_create(params),
            "room.list" => self.room_list(params),
            "room.show" => self.room_show(params),
            "room.update" => self.room_update(params),
            "room.delete" => self.room_delete(params),
            "room.member.add" => self.room_member_add(params),
            "room.member.remove" => self.room_member_remove(params),
            "room.member.stop" => self.room_member_stop(params),
            "room.send" => self.room_send(params),
            "room.skip" => self.room_skip(params),
            "room.history" => self.room_history(params),
            "remote.status" => self.remote_status(params),
            "remote.enable" => self.remote_enable(params),
            "remote.disable" => self.remote_disable(params),
            "remote.pair_start" => self.remote_pair_start(params),
            "remote.pair_cancel" => self.remote_pair_cancel(params),
            "remote.device_list" => self.remote_device_list(params),
            "remote.device_revoke" => self.remote_device_revoke(params),
            "webhook.create" => self.webhook_create(params),
            "webhook.list" => self.webhook_list(params),
            "webhook.delete" => self.webhook_delete(params),
            "push.list" => self.push_list(params),
            "browser.status" => self.browser_status(params),
            "browser.history" => self.browser_history(params),
            "browser.downloads" => self.browser_downloads(params),
            "browser.open" => self.browser_open(params),
            "browser.read" => self.browser_read(params),
            "browser.click" => self.browser_click(params),
            "browser.type" => self.browser_type(params),
            "browser.screenshot" => self.browser_screenshot(params),
            "browser.upload" => self.browser_upload(params),
            "browser.handover" => self.browser_handover(params),
            "browser.handover_action" => self.browser_handover_action(params),
            "browser.handover_done" => self.browser_handover_done(params),
            "browser.close" => self.browser_close(params),
            "core.status" => Ok(json!({ "core": self.probe_core() })),
            other => Err(ServiceError::new("unknown_op", format!("unknown op {other:?}"))),
        }
    }

    fn status(&self) -> Reply {
        let store = self.store();
        let (bots, problems) = registry::list(&self.home)?;
        Ok(json!({
            "version": VERSION,
            "pid": std::process::id(),
            "home": self.home.root(),
            "endpoint": Endpoint::for_home(&self.home).display(),
            "bots": bots.len(),
            "rooms": store.rooms.list().count(),
            "problems": problems,
            "queue": store.counts(None),
            "core": *self.core_health.lock().unwrap(),
        }))
    }

    fn settings_json(&self) -> Reply {
        let mut settings = to_json(&Settings::load(&self.home)?)?;
        settings["keep_awake_supported"] = json!(awake::SUPPORTED);
        settings["primary"] = json!(self.primary());
        // Whoever can be started can do the coding work: the whole registry.
        settings["coding"]["agents"] = json!(self.coding_agents());
        settings["subagents"] = json!(Settings::load(&self.home)?.subagents);
        Ok(settings)
    }

    /// The harnesses that can do coding work, by their ids: those that come
    /// with the app first, as they always were listed, then the others.
    fn coding_agents(&self) -> Vec<String> {
        let known = self.harnesses().unwrap_or_default();
        let first = CODING_AGENTS.iter().map(|agent| (*agent).to_owned());
        let rest = known.iter().map(|harness| harness.id.clone()).filter(|id| !CODING_AGENTS.contains(&id.as_str()));
        first.chain(rest).collect()
    }

    /// Fields left out stay; null clears `primary` and `coding_agent`.
    fn settings_update(&self, params: Params) -> Reply {
        params.only(&["keep_awake", "primary", "coding_agent", "coding_autonomy", "projects", "coding_packs", "coding_cloud", "coding_cloud_public", "embedder", "summaries", "subagents", "caller"])?;
        self.person_only(&params)?;
        let _store = self.store();
        let mut settings = Settings::load(&self.home)?;
        if let Some(keep) = params.optional("keep_awake")? {
            if keep != KeepAwake::Off && !awake::SUPPORTED {
                return Err(ServiceError::new("invalid", "keeping the machine awake is not built for this system yet"));
            }
            settings.keep_awake = keep;
        }
        if params.has("primary") {
            settings.primary = params.optional("primary")?;
            settings.primary.as_ref().map_or(Ok(()), |id| registry::load(&self.home, id).map(drop))?;
        }
        if params.has("coding_agent") {
            settings.coding.agent = params.optional("coding_agent")?;
        }
        if let Some(autonomy) = params.optional("coding_autonomy")? {
            settings.coding.autonomy = autonomy;
        }
        if params.has("coding_cloud") {
            settings.coding.cloud = params.flag("coding_cloud")?;
        }
        // Public repositories that work may go to the cloud for all the same, each as `owner/repo`.
        if let Some(named) = params.optional::<Vec<String>>("coding_cloud_public")? {
            let mut repos = Vec::new();
            for name in named {
                let repo = crate::cloud::repo_of(&format!("https://github.com/{}", name.trim())).filter(|_| !name.contains("://"));
                let Some(repo) = repo else {
                    return Err(ServiceError::new("invalid", format!("{name:?} is not the name of a repository on GitHub: it is <owner>/<repo>")));
                };
                if !repos.contains(&repo) {
                    repos.push(repo);
                }
            }
            settings.coding.cloud_public = repos;
        }
        if let Some(projects) = params.optional("projects")? {
            settings.coding.projects = projects;
        }
        if let Some(packs) = params.optional::<Vec<String>>("coding_packs")? {
            library::check(&packs, &settings.coding.packs, true)?;
            settings.coding.packs = packs;
        }
        // The model for the search by meaning: on this machine, or none.
        if params.has("embedder") {
            let embedder = params.optional::<crate::search::embed::Config>("embedder")?;
            if let Some(embedder) = &embedder {
                embedder.validate()?;
            }
            // Vectors are made from the daemon's next look on, not a minute later.
            if embedder.is_some() {
                self.background_soon();
            }
            settings.embedder = embedder;
        }
        if let Some(on) = params.optional::<bool>("summaries")? {
            settings.summaries_off = !on;
        }
        if let Some(subagents) = params.optional("subagents")? {
            settings.subagents = subagents;
        }
        settings.coding.validate(self.home.root(), &self.coding_agents())?;
        settings.save(&self.home)?;
        let changed: Vec<_> = params.0.keys().filter(|key| *key != "caller").cloned().collect();
        if !changed.is_empty() {
            self.audited(crate::audit::PERSON, None, "settings", format!("changed {}", changed.join(", ")), "changed");
        }
        Ok(json!({ "settings": self.settings_json()? }))
    }

    /// Lets the machine sleep or not, as the person set it.
    fn stay_awake(&self) {
        let Some(hold) = &self.options.awake else { return };
        let now = self.now();
        let keep = Settings::load(&self.home).map(|settings| settings.keep_awake).unwrap_or_default();
        let until = match keep {
            KeepAwake::Off => 0,
            KeepAwake::Always => u64::MAX,
            KeepAwake::Working => {
                // Asks core for each bot, so not at every look.
                if now >= self.look_awake_ms.load(Ordering::Relaxed) {
                    self.look_awake_ms.store(now + AWAKE_LOOK_MS, Ordering::Relaxed);
                    if self.at_work() {
                        self.awake_until_ms.store(now + AWAKE_REST_MS, Ordering::Relaxed);
                    }
                }
                self.awake_until_ms.load(Ordering::Relaxed)
            }
        };
        if let Err(e) = hold(now < until)
            && !self.awake_failed.swap(true, Ordering::Relaxed)
        {
            eprintln!("nightherd-botd: cannot keep the machine awake: {e}");
        }
    }

    /// Whether a bot or a subagent works now, or is about to. One that waits
    /// for the person does nothing until they are back.
    fn at_work(&self) -> bool {
        let mut all: Vec<_> = registry::list(&self.home).map(|(bots, _)| bots).unwrap_or_default().into_iter().map(|bot| (BOT_LABEL, bot.id)).collect();
        {
            let store = self.store();
            if store.routines.all_runs().any(|run| run.state == RunState::Due) {
                return true;
            }
            all.extend(store.tasks.all().filter(|t| t.state.open()).map(|t| (TASK_LABEL, t.id.clone())));
        }
        self.sessions_at_work() || self.jobs_at_work() || self.terminals_at_work() || all.iter().any(|(label, id)| matches!(self.core.find(label, id), Ok(Some(terminal)) if terminal.status == Status::Working))
    }

    // Bots

    fn bot_json(&self, config: &BotConfig) -> Reply {
        let paths = self.home.bot(&config.id)?;
        let mut bot = to_json(config)?;
        bot["directory"] = json!(paths.dir);
        bot["soul"] = json!(paths.soul);
        bot["memory"] = json!(paths.memory);
        bot["skills"] = json!(paths.skills);
        bot["primary"] = json!(self.primary().as_ref() == Some(&config.id));
        // Null until its next start decides it.
        bot["driver"] = json!(config.driver);
        // Who looks at what it is about to do: `daemon`, `tools_only` (in a
        // terminal its program's own commands are not reviewed), `harness` or `person`.
        bot["reviewed_by"] = json!(self.reviewed_by(config));
        bot["session"] = self.session_json(config);
        // What is known of its terminal without asking core; `bot.status` asks.
        bot["terminal"] = self.terminal_seen(config);
        Ok(bot)
    }

    fn bot_create(&self, params: Params) -> Reply {
        params.only(&SETTINGS)?;
        let id = params.text("id")?;
        let name = params.optional::<String>("name")?;
        let mut config = BotConfig::new(id.clone(), name.unwrap_or(id))?;
        config.packs = self.packs_of_the_maker(&params)?;
        apply_settings(&mut config, &params)?;
        if config.driver.is_none() {
            // A new bot has nothing to move away from: decided here, not at its first start.
            config.driver = Some(config.default_driver(&self.harnesses()?));
        }
        self.may_drive(&params)?;
        self.may_call(&params)?;
        // Where a bot changes files without a question is the person's to say:
        // one that another bot makes with a folder to work in asks, as before
        // there was `balanced`, until the person says otherwise.
        if !params.has("autonomy") && params.has("working_directory") && self.owner(&params)?.is_some() {
            config.autonomy = Autonomy::Ask;
        }
        let begins = if params.has("autonomy") { Autonomy::Ask } else { config.autonomy };
        self.may_loosen(&params, begins)?;
        self.may_introduce(&params)?;
        self.may_reach(&config)?;
        let mut store = self.store();
        store.finish_deletion(&config.id, self.now())?;
        let config = registry::create(&self.home, config, self.now())?;
        drop(store);
        self.note_permissions(&self.actor(&params), None, &config);
        Ok(json!({ "bot": self.bot_json(&config)? }))
    }

    /// Each with what its adapter can do at best, if it has one.
    fn harness_list(&self, params: Params) -> Reply {
        params.only(&[])?;
        let (known, problems) = (self.options.harnesses)(&self.home)?;
        let harnesses: Vec<_> = known
            .iter()
            .map(|known| {
                let mut harness = json!(known);
                harness["capabilities"] = json!(known.adapter().map(|adapter| adapter.capabilities()));
                harness
            })
            .collect();
        Ok(json!({ "harnesses": harnesses, "problems": problems }))
    }

    fn bot_list(&self) -> Reply {
        let store = self.store();
        let (configs, problems) = registry::list(&self.home)?;
        let mut bots = Vec::new();
        for config in &configs {
            let mut bot = self.bot_json(config)?;
            bot["queue"] = json!(store.counts(Some(&config.id)));
            bot["message_count"] = json!(store.message_count(&config.id));
            bot["last"] = json!(store.last_said(&config.id));
            bot["pending_changes"] = json!(store.changes.pending(&config.id));
            bot["pending_facts"] = json!(self.pending_facts(&config.id));
            bot["open_choices"] = json!(store.open(&config.id).count());
            let proposed = store.routines.of(&config.id).filter(|r| r.state == RoutineState::Proposed);
            bot["proposed_routines"] = json!(proposed.count());
            bots.push(bot);
        }
        Ok(json!({ "bots": bots, "problems": problems }))
    }

    fn bot_show(&self, params: Params) -> Reply {
        params.only(&["id"])?;
        let id = params.text("id")?;
        let store = self.store();
        let mut bot = self.bot_json(&registry::load(&self.home, &id)?)?;
        bot["queue"] = json!(store.counts(Some(&id)));
        bot["message_count"] = json!(store.message_count(&id));
        bot["pending_changes"] = json!(store.changes.pending(&id));
        bot["pending_facts"] = json!(self.pending_facts(&id));
        bot["open_choices"] = json!(store.open(&id).count());
        Ok(json!({ "bot": bot }))
    }

    /// Fields left out stay; null clears an optional one. `labels` is merged,
    /// and an empty or null value removes that label.
    fn bot_update(&self, params: Params) -> Reply {
        params.only(&SETTINGS)?;
        let id = params.text("id")?;
        // Before the store is held: core is asked whose terminal the caller's is.
        self.may_loosen(&params, registry::load(&self.home, &id)?.autonomy)?;
        self.may_introduce(&params)?;
        self.may_drive(&params)?;
        self.may_call(&params)?;
        if params.has("packs") {
            self.person_only(&params)?;
        }
        let known = self.harnesses()?;
        let (before, config) = {
            let store = self.store();
            let before = registry::load(&self.home, &id)?;
            let mut config = before.clone();
            if let Some(name) = params.optional::<String>("name")? {
                config.name = name;
            }
            apply_settings(&mut config, &params)?;
            // Another program may not speak the way the one before did.
            let moved = (&before.harness, &before.command) != (&config.harness, &config.command);
            if moved
                && !params.has("driver")
                && config.driver.is_some_and(Driver::structured)
                && config.validate(&known).is_err()
            {
                config.driver = Some(config.default_driver(&known));
            }
            let link = store
                .channels
                .links()
                .find(|(_, link)| link.reader.is(&store, &id));
            // In a session of the daemon's, a turn from there is held to
            // asking. In a terminal its program would decide by itself.
            if let Some((_, link)) = link.filter(|_| config.autonomy.loose() && !config.held_outside()) {
                let error = format!(
                    "{id} reads the channel {}, where others write to it, and in a terminal it cannot be made to ask you \
                     for a turn from there. Run it without a terminal (--driver structured), or leave it at balanced or ask",
                    link.name
                );
                return Err(ServiceError::new("not_allowed", error));
            }
            self.may_reach(&config)?;
            config.version = CONFIG_VERSION;
            (before, registry::update(&self.home, config, self.now())?)
        };
        self.note_permissions(&self.actor(&params), Some(&before), &config);
        // A session of the program it was goes; the next message opens one of what it is now.
        if (&before.harness, &before.command, before.driver)
            != (&config.harness, &config.command, config.driver)
        {
            self.close_session(&id, true);
        }
        // Nor is the conversation of the program it was there to go on with.
        if (&before.harness, &before.command, before.driver, &before.working_directory)
            != (&config.harness, &config.command, config.driver, &config.working_directory)
        {
            self.forget_conversation(&id);
        }
        Ok(json!({ "bot": self.bot_json(&config)? }))
    }

    /// Only the person says how a bot's program is run: in a terminal they see all
    /// it does, and without one what it asks comes to them another way.
    fn may_drive(&self, params: &Params) -> Result<(), ServiceError> {
        if params.has("driver") {
            self.person_only(params)?;
        }
        Ok(())
    }

    /// Only the person lets a bot call tools from blocks in its answers: what
    /// its terminal shows is then acted on.
    fn may_call(&self, params: &Params) -> Result<(), ServiceError> {
        if params.has("reply_tools") {
            self.person_only(params)?;
        }
        Ok(())
    }

    /// A bot that another one makes begins with what the person gave that
    /// one, and any other with what every bot begins with (`library::usual`).
    /// What the person names is all it has.
    fn packs_of_the_maker(&self, params: &Params) -> Result<Vec<String>, ServiceError> {
        if params.has("packs") {
            self.person_only(params)?;
            return Ok(Vec::new());
        }
        let maker = self.owner(params)?.filter(|(label, _)| *label == BOT_LABEL);
        Ok(maker.and_then(|(_, id)| registry::load(&self.home, &id).ok()).map(|maker| maker.packs).unwrap_or_else(library::usual))
    }

    /// Bots from before there was the `core` pack get it once, in front of
    /// what they have, and the person is told so in each one's chat. From
    /// then on its file says that its packs are settled, so a bot that the
    /// person takes `core` from stays without it.
    fn packs_recover(&self) {
        let Ok((bots, _)) = registry::list(&self.home) else {
            return;
        };
        for mut config in bots.into_iter().filter(|config| !config.packs_settled) {
            let added = !config.packs.iter().any(|pack| pack == library::CORE);
            if added {
                config.packs.insert(0, library::CORE.to_owned());
            }
            config.packs_settled = true;
            let now = self.now();
            let mut store = self.store();
            if let Err(e) = registry::update(&self.home, config.clone(), now) {
                eprintln!("nightherd-botd: cannot settle the packs of {}: {e}", config.id);
                continue;
            }
            if !added {
                continue;
            }
            let rest: Vec<&str> = config.packs.iter().map(String::as_str).filter(|pack| *pack != library::CORE).collect();
            let text = format!(
                "[nightherd] {} now has the skills that every assistant begins with: writing for you to send, remembering and finding things, handing work on, making files and showing results. To see them: {} library show {}. To switch them off: {} bot update {} --packs={}",
                config.name,
                self.command(),
                library::CORE,
                self.command(),
                config.id,
                rest.join(",")
            );
            if let Err(e) = store.notice(&config.id, &format!("packs-core-{}", config.id), &text, now) {
                eprintln!("nightherd-botd: cannot tell of the new skills of {}: {e}", config.id);
            }
            drop(store);
            self.audited(crate::audit::DAEMON, Some(&config.id), "skills", "the pack core was switched on (every bot begins with it now)", "changed");
        }
    }

    /// Only the person lets a bot do things without asking them, and says where.
    /// A bot can put it back to `ask`, and no more: not to `balanced` either,
    /// nor move the folder where a balanced bot changes files without a question.
    fn may_loosen(&self, params: &Params, before: Autonomy) -> Result<(), ServiceError> {
        let named = params.optional::<Autonomy>("autonomy")?;
        let after = named.unwrap_or(before);
        let raised = named.is_some_and(|named| named != Autonomy::Ask && named != before);
        let more = after.loose() && ["autonomy", "harness", "working_directory"].iter().any(|name| params.has(name));
        let moved = after == Autonomy::Balanced && params.has("working_directory");
        let command = params.optional::<Vec<String>>("command")?.unwrap_or_default();
        if more || raised || moved || tasks::approves_itself(&command) {
            self.person_only(params)?;
        }
        Ok(())
    }

    /// The main bot is told the names of the others and what they are for. What
    /// is written from outside must not get there.
    fn may_introduce(&self, params: &Params) -> Result<(), ServiceError> {
        if !params.has("name") && !params.has("about") {
            return Ok(());
        }
        let Some((label, id)) = self.owner(params)? else { return Ok(()) };
        let store = self.store();
        let outside = if label == TASK_LABEL { store.tasks.find(&id).is_some_and(|task| task.outside) } else { store.outside(&id) };
        if outside {
            return Err(ServiceError::new("not_allowed", "what this comes from was written outside; the person has to say what a bot is called and for"));
        }
        Ok(())
    }

    /// What is in the folder of the bots says how far each of them may go, so
    /// one that changes files without asking works somewhere else.
    fn may_reach(&self, config: &BotConfig) -> io::Result<()> {
        // A balanced bot may work in its own folder there: the review keeps
        // it from what decides over it (see `review`).
        if !config.autonomy.loose() {
            return Ok(());
        }
        let invalid = |error: String| Err(io::Error::new(io::ErrorKind::InvalidInput, error));
        let Some(dir) = &config.working_directory else {
            return invalid("a bot that does things without asking needs a folder to work in".into());
        };
        if shares(dir, self.home.root()) {
            let error = format!("{} has the settings of the bots in it; one that does things without asking has to work in another folder", dir.display());
            return invalid(error);
        }
        Ok(())
    }

    /// What is written from outside must not get to a bot that does things
    /// without asking, also not through another one.
    fn may_tell(&self, store: &Store, from: &str, to: &BotConfig) -> Result<(), ServiceError> {
        if !to.held_outside() && store.outside(from) {
            let error = format!("{} does things without asking, and {from} was just written to from outside; the person has to pass it on", to.id);
            return Err(ServiceError::new("not_allowed", error));
        }
        Ok(())
    }

    /// The bot's terminal keeps running unless `kill_terminal`. A delivery under
    /// way ends first: what it types must not reach a new bot with this id.
    fn bot_delete(&self, params: Params) -> Reply {
        params.only(&["id", "kill_terminal"])?;
        let id = params.text("id")?;
        if !registry::exists(&self.home, &id)? {
            registry::load(&self.home, &id)?;
        }
        let kill = params.flag("kill_terminal")?;
        let mut killed = None;
        let deadline = Instant::now() + self.options.delivery_wait;
        let mut slot = Flushing::begin(&self.flushing, &id);
        if slot.is_none() {
            if kill {
                // Without its terminal the delivery has nothing to wait for.
                killed = self.kill_terminal(&id)?;
            }
            slot = Flushing::wait(&self.flushing, &id, deadline);
        }
        let Some(_slot) = slot else {
            let error = format!("a delivery to {id:?} is still under way; not deleted, try again");
            return Err(ServiceError::new("busy", error));
        };
        if kill {
            // Also one that the delivery just started.
            killed = self.kill_terminal(&id)?.or(killed);
        }
        self.end_subagents(&id);
        // Before its records go: nothing it still says may reach a new bot with this id.
        self.forget_session(&id);
        let mut store = self.store();
        // First: a new bot with this id is not the main one by that.
        if let Some(mut settings) = Settings::load(&self.home).ok().filter(|settings| settings.primary.as_ref() == Some(&id)) {
            settings.primary = None;
            settings.save(&self.home)?;
        }
        registry::move_to_trash(&self.home, &id)?;
        let asked: Vec<_> = store.questions().filter(|m| m.bot == id).cloned().collect();
        for question in asked {
            self.bring_answer(&mut store, &question, Err("the bot was deleted".into()))?;
        }
        store.remove_bot(&id, self.now())?;
        // What was summed up of its chat goes with the chat.
        if let Err(e) = crate::summaries::forget_conv(&self.home, &crate::timeline::bot_conv(&id)) {
            eprintln!("nightherd-botd: cannot remove the summaries of {id}: {e}");
        }
        registry::empty_trash(&self.home, &id)?;
        replies::forget(&self.home, &id);
        context::forget(&self.home, &id);
        self.forget_terminal(&id);
        drop(store);
        // Its browser ends, and what it was signed in to goes with its profile.
        self.browser_forget(&id);
        // And what the search has of its chat and its notes.
        self.search_refresh();
        Ok(json!({ "deleted": id, "killed_terminal": killed }))
    }

    // Terminals

    /// Ends the bot's terminal, if it has one, and returns its address.
    fn kill_terminal(&self, id: &str) -> Result<Option<String>, CoreError> {
        let _launching = self.launching.lock().unwrap();
        let Some(terminal) = self.core.find(BOT_LABEL, id)? else {
            return Ok(None);
        };
        self.core.kill(&terminal.address)?;
        Ok(Some(terminal.address))
    }

    fn bot_status(&self, params: Params) -> Reply {
        params.only(&["id"])?;
        let id = params.text("id")?;
        let config = registry::load(&self.home, &id)?;
        // One without a terminal has `session` instead, and needs no core for it.
        let session = self.session_json(&config);
        // What core says of its terminal, what the daemon follows of it, and
        // what its program says of its work.
        let terminal = match session.is_null() {
            true => self.find_terminal(&id)?.map(|terminal| self.terminal_json(&config, &terminal)),
            false => None,
        };
        Ok(json!({ "id": id, "driver": config.driver, "terminal": terminal, "session": session }))
    }

    /// Finds the bot's terminal or starts one; for a bot without a terminal,
    /// its session. `restart` ends a running one first, e.g. for its new
    /// settings: a session then goes on with the same conversation.
    fn bot_start(&self, params: Params) -> Reply {
        params.only(&["id", "restart", "anew", "caller"])?;
        let id = params.text("id")?;
        let config = registry::load(&self.home, &id)?;
        // Anew: the one that runs is ended, and the next one does not go on with its conversation.
        // It begins with what the chat still has, so without what the person deleted. Only the person says so.
        let anew = params.flag("anew")?;
        if anew {
            self.person_only(&params)?;
        }
        let restart = params.flag("restart")? || anew;
        let in_session = config.driver.is_some_and(Driver::structured);
        if restart {
            let _launching = self.launching.lock().unwrap();
            // Also one left from before the bot ran without a terminal. Core need not be there for that.
            let found = if in_session {
                self.find_terminal(&id).ok().flatten()
            } else {
                self.find_terminal(&id)?
            };
            if let Some(terminal) = found {
                let killed = self.core.kill(&terminal.address);
                if !in_session {
                    killed?;
                }
            }
        }
        let driver = self.launch_driver(&config)?;
        if driver.structured() {
            // The decision may be new.
            let config = registry::load(&self.home, &id)?;
            if restart {
                self.close_session(&id, true);
            }
            if anew {
                self.session_anew(&id);
            }
            let (_, started) = self.ensure_session(&config, driver)?;
            return Ok(
                json!({ "id": id, "driver": driver, "terminal": null, "session": self.session_json(&config), "started": started }),
            );
        }
        if anew {
            self.forget_conversation(&id);
        }
        let (terminal, started) = self.ensure_terminal(&config)?;
        Ok(
            json!({ "id": id, "driver": driver, "terminal": terminal, "session": null, "started": started }),
        )
    }

    /// The bot's terminal, and whether it was started just now.
    pub fn ensure_terminal(&self, config: &BotConfig) -> Result<(Terminal, bool), CoreError> {
        let _launching = self.launching.lock().unwrap();
        if let Some(terminal) = self.find_terminal(&config.id)? {
            if !self.lost_program(config, &terminal)? {
                return Ok((terminal, false));
            }
            self.core.kill(&terminal.address)?;
        }
        let failed = |e: io::Error| CoreError::Failed(e.to_string());
        self.may_reach(config).map_err(failed)?;
        let mut labels = config.labels.clone();
        // A bot.json edited by hand was not checked for these.
        labels.retain(|key, _| !RESERVED_LABELS.contains(&key.as_str()));
        labels.insert(BOT_LABEL.into(), config.id.clone());
        labels.insert(SEEN_LABEL.into(), "0".into());
        let cwd = match &config.working_directory {
            Some(dir) => dir.clone(),
            None => self.home.bot(&config.id).map_err(failed)?.dir,
        };
        let mut argv = self
            .harnesses()
            .and_then(|known| config.argv_among(&known))
            .map_err(failed)?;
        let (mut told, mut resumes) = (None, false);
        if config.command.is_none() {
            // Whoever the person chose for the coding work gets it without another question.
            let coding = Settings::load(&self.home).is_ok_and(|settings| settings.coding.agent.is_some());
            // Its hooks, the daemon's tools, and the conversation to go on with.
            let known = self.terminal_known(config);
            let (args, resuming) = self.terminal_args(config, &known, coding).map_err(failed)?;
            argv.extend(args);
            resumes = resuming;
            // Without it the bot still starts; its first message says it then.
            let text = self.context(&mut self.store(), config).map(|c| c.text).unwrap_or_default();
            let args = context::launch_args(&self.home, &config.harness, &config.id, &text).map_err(failed)?;
            told = (!args.is_empty()).then_some(text);
            argv.extend(args);
        }
        let address = self.core.start(&Launch {
            argv,
            cwd,
            labels,
            keep: true,
            ..Default::default()
        })?;
        if let Some(text) = told {
            // Not remembered, it is only said once more.
            let _ = context::told(&self.home, &config.id, &address, &text);
        }
        self.terminal_started(&config.id, &address, resumes);
        let status = Status::Unknown;
        Ok((Terminal { address, status }, true))
    }

    /// Whether core put a plain shell where the bot's program ran, as it does
    /// after a reboot. It would never be ready for a message.
    fn lost_program(&self, config: &BotConfig, terminal: &Terminal) -> Result<bool, CoreError> {
        // One whose own program is a shell has lost nothing.
        let argv = self.harnesses().and_then(|known| config.argv_among(&known));
        if terminal.status != Status::Unknown || argv.is_ok_and(|argv| is_bare_shell(&argv)) {
            return Ok(false);
        }
        Ok(self.core.get(&terminal.address)?.is_some_and(|record| record.bare_shell))
    }

    fn find_terminal(&self, id: &str) -> Result<Option<Terminal>, CoreError> {
        let found = self.core.find(BOT_LABEL, id);
        match &found {
            Ok(_) => self.note_core(json!({ "state": "available" })),
            Err(e) => self.note_core(json!({ "state": "unavailable", "error": e.to_string() })),
        }
        found
    }

    fn note_core(&self, mut health: Value) {
        health["checked_at"] = time::rfc3339(self.now()).into();
        *self.core_health.lock().unwrap() = health;
    }

    fn probe_core(&self) -> Value {
        self.note_core(match self.core.probe() {
            Ok(info) => json!({ "state": "available", "hc": info.hc, "version": info.version }),
            Err(e) => json!({ "state": "unavailable", "error": e.to_string() }),
        });
        self.core_health.lock().unwrap().clone()
    }

    // Messages

    fn message_send(&self, params: Params) -> Reply {
        params.only(&["bot", "text", "message_id", "client_id", "deliver", "keep_secret", "attachments"])?;
        self.no_secret(&params)?;
        // A word to stop, to a bot with something to stop, is not for the bot to read.
        if let Some(stopped) = self.stop_asked(&params)? {
            return Ok(stopped);
        }
        self.enqueue(&params, "bot", Kind::Message, USER.into(), None)
    }

    /// What the person writes goes into a transcript and to a bot's program,
    /// which is no place for a password. A message that looks like it has
    /// one is held back with a code of its own, so that whoever sent it can
    /// offer the vault, or send it all the same with `keep_secret`.
    fn no_secret(&self, params: &Params) -> Result<(), ServiceError> {
        if params.flag("keep_secret")? {
            return Ok(());
        }
        let text = params.optional::<String>("text")?.unwrap_or_default();
        let mut found = crate::guard::scan(&text);
        found.retain(|f| f.risk == crate::guard::Risk::Secret);
        if found.is_empty() {
            return Ok(());
        }
        let error = format!(
            "this looks like it has a secret in it: {}. It was not sent. Keep it in the vault instead (nightherd-botd vault set <name>), \
             or send it as it is with --keep-secret",
            crate::guard::describe(&found)
        );
        Err(ServiceError::new("secret_found", error))
    }

    /// With `ask`, the answer comes back to the sender as a message. With
    /// `hand_off`, the other bot takes the whole job, and what comes of it is
    /// shown in the conversation the work began in (see `collab`).
    fn dm(&self, params: Params) -> Reply {
        params.only(&["from", "to", "text", "message_id", "client_id", "deliver", "ask", "hand_off"])?;
        let (from, to) = (params.text("from")?, params.text("to")?);
        registry::load(&self.home, &from)?;
        if from == to {
            return Err(ServiceError::new("invalid", "a bot cannot dm itself"));
        }
        let ask = params.flag("ask")? || params.flag("hand_off")?;
        let trail = {
            let store = self.store();
            self.may_tell(&store, &from, &registry::load(&self.home, &to)?)?;
            // Sent once more, it is not one more.
            let known = params.optional::<String>("message_id")?.is_some_and(|id| store.get(&to, &id).is_some());
            if ask && !known {
                self.may_ask(&store, &from)?;
            } else if !known {
                // A plain dm has no answer to wait for, but it is one more in the row.
                self.may_pass(&store, &from)?;
            }
            let trail = store.trail(&from);
            Trail { chain: trail.chain + 1, ..trail }
        };
        self.enqueue(&params, "to", if ask { Kind::Question } else { Kind::Dm }, from, Some(trail))
    }

    /// What a bot answered, for its transcript. Nothing is typed anywhere.
    fn bot_reply(&self, params: Params) -> Reply {
        params.only(&["bot", "text", "message_id", "failed", "answers", "mixed", "current", "session"])?;
        let bot = params.text("bot")?;
        let failed = params.flag("failed")?;
        // The bot hands in the answer of its turn itself (`reply`). In a
        // session it is what the turn ends with, in place of its last words.
        let current = params.flag("current")?;
        if current && self.session_reply(&bot, &params.text("text")?) {
            return Ok(json!({ "bot": bot, "message_id": null, "duplicate": false, "accepted": "session" }));
        }
        // A subagent's harness reports the same way, under the job's id.
        if self.store().tasks.find(&bot).is_some() {
            let new = self.take_report(&bot, params.text("text")?, failed)?;
            return Ok(json!({ "bot": bot, "message_id": null, "duplicate": !new }));
        }
        let config = registry::load(&self.home, &bot)?;
        // The harness's hook says which conversation this is, to go on with later.
        self.conversation_named(&config, params.optional("session")?);
        let id = params.optional::<String>("message_id")?;
        // Reported once more: the tools it called are not run once more.
        if let Some(id) = id.as_ref().filter(|id| self.store().replied(&bot, id)) {
            return Ok(json!({ "bot": bot, "message_id": id, "duplicate": true }));
        }
        // Before the store is held: tools called from blocks in the answer run
        // as requests of their own.
        let text = match failed {
            true => params.text("text")?,
            false => self.reply_tools(&config, params.text("text")?),
        };
        // The turn that the daemon follows in its terminal ends with this.
        self.terminal_replied(&bot, failed);
        if text.trim().is_empty() && config.reply_tools {
            // Nothing but calls of tools: what they return is its next message.
            return Ok(json!({ "bot": bot, "message_id": null, "duplicate": false, "accepted": "tools" }));
        }
        let mut store = self.store();
        let answers = params.optional::<String>("answers")?;
        if let Some(message_id) = answers.as_ref().filter(|id| !id.is_empty()) {
            validate_message_id(message_id)?;
        }
        let mixed = params.flag("mixed")?;
        let mut turn = answers.map(|id| Turn { message_id: Some(id).filter(|id| !id.is_empty()), mixed });
        if current && turn.is_none() {
            turn = store.turn_now(&bot);
        }
        let via = Some(if current { "reply" } else { "hook" });
        let new = NewReply { id, text, failed, turn, by_routine: false, screen: false, shows: Default::default(), via, room: None };
        let (id, new) = self.answered(&mut store, &bot, new, true)?;
        Ok(json!({ "bot": bot, "message_id": id, "duplicate": !new }))
    }

    /// The bot's harness was given something to do: one of the daemon's messages, or anything else.
    fn bot_prompt(&self, params: Params) -> Reply {
        params.only(&["bot", "message_id", "session"])?;
        let bot = params.text("bot")?;
        let message_id = params.optional::<String>("message_id")?;
        let session = params.optional::<String>("session")?;
        let mut store = self.store();
        // Of a subagent only the end matters.
        if store.tasks.find(&bot).is_none() {
            let config = registry::load(&self.home, &bot)?;
            store.prompted(&bot, message_id);
            drop(store);
            self.conversation_named(&config, session);
        }
        Ok(json!({ "bot": bot }))
    }

    fn enqueue(&self, params: &Params, to: &str, kind: Kind, from: String, trail: Option<Trail>) -> Reply {
        let bot = params.text(to)?;
        let deliver = params.flag("deliver")?;
        // Files of the person's: such a message needs no text.
        let attachments = match kind {
            Kind::Message => {
                registry::load(&self.home, &bot)?;
                self.attached(params)?
            }
            _ => Vec::new(),
        };
        let text = match attachments.is_empty() {
            true => params.text("text")?,
            false => params.optional("text")?.unwrap_or_default(),
        };
        let new = NewMessage {
            bot: bot.clone(),
            kind,
            from,
            text,
            message_id: params.optional("message_id")?,
            client_id: params.optional("client_id")?,
            trail,
            origin: None,
            // Only `dm` takes the word for it.
            hand_off: kind == Kind::Question && params.flag("hand_off")?,
        };
        // What one bot hands to another belongs to the turn it is at.
        let hands = matches!(kind, Kind::Dm | Kind::Question).then(|| new.from.clone());
        let at = hands.as_ref().and_then(|from| self.active_turn(from));
        let (mut message, duplicate, in_session) = {
            let mut store = self.store();
            let in_session = registry::load(&self.home, &bot)?
                .driver
                .is_some_and(Driver::structured);
            let parent = match &hands {
                Some(from) => self.started_from(&mut store, from, at)?,
                None => None,
            };
            // A request between bots says where the work it belongs to began.
            let mut new = new;
            let origin = match (&parent, &hands) {
                (Some(parent), _) => self.origin_of(&store, parent),
                // Nothing on record led to it: it begins in the chat of the
                // bot that hands it over, and is its own beginning.
                (None, Some(from)) => {
                    let id = new.message_id.get_or_insert_with(|| crate::store::new_message_id(self.now()));
                    Some(work::Origin { origin_conv: crate::timeline::bot_conv(from), work_tree: work::turn(&bot, id) })
                }
                (None, None) => None,
            };
            new.origin = origin;
            // What is too long to type into a terminal goes there as a file.
            let (message, duplicate) = store.enqueue_attached(new, attachments, self.now(), MAX_SESSION_TEXT_BYTES)?;
            if let (Some(parent), false) = (parent, duplicate) {
                store.work.add(&work::turn(&bot, &message.message_id), work::Kind::Request, &bot, Some(parent), self.now())?;
            }
            (message, duplicate, in_session)
        };
        let mut delivery = None;
        // What the person writes to a bot at work changes its direction now, not after its turn.
        // In a terminal the daemon may not know of work that it did not begin:
        // core is asked, so that such work is not waited out either.
        let steers = kind == Kind::Message
            && match in_session {
                true => self.session_status(&bot).is_some_and(|status| status != harness::SessionStatus::Idle),
                false => true,
            };
        if (deliver || steers) && message.state == State::Queued {
            // A bot in a terminal that turns out not to work takes it at the next look, as ever.
            let only_steer = !deliver && !in_session;
            // A delivery to the bot that is under way is waited for: after it
            // the message goes in at once, not at the daemon's next look.
            let wait = if steers { STEER_WAIT } else { Duration::ZERO };
            delivery = match self.flush_after(&bot, false, only_steer, wait) {
                Ok(flushed) if only_steer && flushed.outcome != Outcome::Delivered => None,
                Ok(flushed) => Some(flushed),
                Err(e) if deliver => return Err(e),
                // It is queued, and the next look tries again.
                Err(_) => None,
            };
            if let Some(now) = self.store().get(&bot, &message.message_id) {
                message = now.clone();
            }
        }
        // What the person writes to a bot without a terminal does not wait for the next look.
        // Whoever sent it is not kept waiting while a session opens: the daemon delivers it.
        if in_session && kind == Kind::Message && message.state == State::Queued {
            self.hurried.lock().unwrap().insert(bot);
        }
        Ok(json!({ "message": message, "duplicate": duplicate, "delivery": delivery }))
    }

    /// Without `all`: what is waiting or failed.
    fn queue_list(&self, params: Params) -> Reply {
        params.only(&["bot", "all"])?;
        let all = params.flag("all")?;
        let store = self.store();
        let bots = self.chosen_bots(&params)?;
        let messages: Vec<&Message> = bots
            .iter()
            .flat_map(|bot| store.messages(bot))
            .filter(|m| all || !matches!(m.state, State::Delivered | State::Cancelled))
            .collect();
        Ok(json!({ "messages": messages }))
    }

    /// Asked for by someone, so backoffs don't count. Readiness still does.
    /// Bots don't wait for each other.
    fn queue_flush(&self, params: Params) -> Reply {
        params.only(&["bot"])?;
        let bots = self.chosen_bots(&params)?;
        let results = thread::scope(|scope| {
            let flushes: Vec<_> = bots
                .iter()
                .map(|bot| scope.spawn(|| self.flush_bot(bot, true)))
                .collect();
            let results = flushes.into_iter().map(|flush| flush.join().unwrap());
            results.collect::<Result<Vec<_>, _>>()
        })?;
        Ok(json!({ "results": results }))
    }

    /// The same, but deliveries that outlast `delivery_wait` are reported as
    /// busy and go on by themselves.
    fn queue_flush_served(self: &Arc<Self>, params: Params) -> Reply {
        params.only(&["bot"])?;
        let bots = self.chosen_bots(&params)?;
        let deadline = Instant::now() + self.options.delivery_wait;
        let (sender, finished) = mpsc::channel();
        for (index, bot) in bots.iter().cloned().enumerate() {
            let (service, sender) = (Arc::clone(self), sender.clone());
            thread::spawn(move || {
                let result = service.flush_bot(&bot, true);
                if let Err(mpsc::SendError((_, Err(e)))) = sender.send((index, result)) {
                    eprintln!("nightherd-botd: cannot deliver to {bot}: {}", e.message);
                }
            });
        }
        drop(sender);
        let mut results: Vec<_> = bots.iter().map(|bot| Flushed::new(bot, Outcome::Busy)).collect();
        while let Ok((index, result)) =
            finished.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            results[index] = result?;
        }
        Ok(json!({ "results": results }))
    }

    fn history_list(&self, params: Params) -> Reply {
        params.only(&["bot", "limit", "before"])?;
        let bot = params.text("bot")?;
        let limit = params.optional("limit")?.unwrap_or(DEFAULT_HISTORY);
        let before = params.optional("before")?;
        let store = self.store();
        registry::load(&self.home, &bot)?;
        let mut entries = to_json(&store.history(&bot, limit, before)?)?;
        drop(store);
        if self.for_the_person(&params) {
            for entry in entries.as_array_mut().into_iter().flatten() {
                crate::timeline::hide_secrets(&mut entry["message"]["text"]);
                hide_names(&mut entry["message"]["attachments"]);
            }
        }
        Ok(json!({ "bot": bot, "entries": entries }))
    }

    /// Whether what is answered is shown to the person: then the texts of a
    /// log have their secrets masked, as a chat has (see
    /// `timeline::hide_secrets`). A bot that asks gets them as they were
    /// said: it answers from them. The store itself is never changed.
    fn for_the_person(&self, params: &Params) -> bool {
        !matches!(self.owner(params), Ok(Some(_)))
    }

    /// The bot a request names, else every bot.
    fn chosen_bots(&self, params: &Params) -> Result<Vec<String>, ServiceError> {
        if let Some(bot) = params.optional::<String>("bot")? {
            registry::load(&self.home, &bot)?;
            return Ok(vec![bot]);
        }
        let bots = registry::list(&self.home)?.0;
        Ok(bots.into_iter().map(|b| b.id).collect())
    }

    // Rooms

    fn room_create(&self, params: Params) -> Reply {
        params.only(&["id", "name", "members", "default_host", "max_hops", "max_replies_per_turn"])?;
        let id = params.text("id")?;
        let name = params.optional::<String>("name")?;
        let mut room = Room::new(id.clone(), name.unwrap_or(id));
        for bot in params.optional::<Vec<String>>("members")?.unwrap_or_default() {
            if !room.has(&bot) {
                room.members.push(bot);
            }
        }
        apply_room_settings(&mut room, &params)?;
        room.validate()?;
        let mut store = self.store();
        for bot in &room.members {
            registry::load(&self.home, bot)?;
        }
        let room = store.rooms.create(room, self.now())?;
        Ok(json!({ "room": room_json(&store, &room)? }))
    }

    fn room_list(&self, params: Params) -> Reply {
        params.only(&[])?;
        let store = self.store();
        let rooms = store.rooms.list().map(|room| room_json(&store, room));
        let rooms = rooms.collect::<Result<Vec<_>, _>>()?;
        Ok(json!({ "rooms": rooms, "problems": store.rooms.problems() }))
    }

    fn room_show(&self, params: Params) -> Reply {
        params.only(&["id"])?;
        let store = self.store();
        let room = store.rooms.get(&params.text("id")?)?;
        Ok(json!({ "room": room_json(&store, room)? }))
    }

    /// Fields left out stay; a null `default_host` clears it.
    fn room_update(&self, params: Params) -> Reply {
        params.only(&["id", "name", "default_host", "max_hops", "max_replies_per_turn"])?;
        let id = params.text("id")?;
        let mut store = self.store();
        let mut room = store.rooms.get(&id)?.clone();
        if let Some(name) = params.optional("name")? {
            room.name = name;
        }
        apply_room_settings(&mut room, &params)?;
        let room = store.rooms.update(&id, self.now(), |known| *known = room)?;
        Ok(json!({ "room": room_json(&store, &room)? }))
    }

    fn room_delete(&self, params: Params) -> Reply {
        params.only(&["id"])?;
        let id = params.text("id")?;
        let mut store = self.store();
        // First, so that a crash in between leaves a room that can be deleted again.
        for bot in store.pending_bots() {
            store.cancel_room(&bot, &id, "the room was deleted", self.now())?;
        }
        store.channels.forget(&Reader::Room(id.clone()), self.now())?;
        store.rooms.delete(&id)?;
        store.timeline.remove(&crate::timeline::room_conv(&id))?;
        drop(store);
        // What was summed up of it, and what the search has of it.
        if let Err(e) = crate::summaries::forget_conv(&self.home, &crate::timeline::room_conv(&id)) {
            eprintln!("nightherd-botd: cannot remove the summaries of the room {id}: {e}");
        }
        self.search_refresh();
        Ok(json!({ "deleted": id }))
    }

    /// Joining twice is fine.
    fn room_member_add(&self, params: Params) -> Reply {
        params.only(&["room", "bot"])?;
        let (id, bot) = (params.text("room")?, params.text("bot")?);
        let mut store = self.store();
        let mut room = store.rooms.get(&id)?.clone();
        registry::load(&self.home, &bot)?;
        if !room.has(&bot) {
            room = store.rooms.update(&id, self.now(), |room| room.members.push(bot))?;
        }
        Ok(json!({ "room": room_json(&store, &room)? }))
    }

    /// What the room still has queued for the bot is taken back.
    fn room_member_remove(&self, params: Params) -> Reply {
        params.only(&["room", "bot"])?;
        let (id, bot) = (params.text("room")?, params.text("bot")?);
        let mut store = self.store();
        // First, so that a crash in between leaves a member that can be removed again.
        let cancelled = store.cancel_room(&bot, &id, "the bot left the room", self.now())?;
        let room = store.rooms.leave(&id, &bot, self.now())?;
        Ok(json!({ "room": room_json(&store, &room)?, "cancelled": cancelled }))
    }

    /// Takes back what waits. A turn already under way goes on: `terminal` says
    /// where, for whoever wants to interrupt it there.
    /// With `interrupt`, the turn that a message of the room began in the bot
    /// is stopped too, if it is at one.
    fn room_member_stop(&self, params: Params) -> Reply {
        params.only(&["room", "bot", "interrupt"])?;
        let (id, bot) = (params.text("room")?, params.text("bot")?);
        let cancelled = {
            let mut store = self.store();
            store.rooms.get(&id)?;
            registry::load(&self.home, &bot)?;
            store.cancel_room(&bot, &id, "stopped", self.now())?
        };
        let stopped = match params.flag("interrupt")? {
            true => Some(self.interrupt_for_room(&bot, &id)?),
            false => None,
        };
        // The cancelling is done whether or not core answers.
        let terminal = self.find_terminal(&bot).ok().flatten();
        Ok(json!({ "room": id, "bot": bot, "cancelled": cancelled, "terminal": terminal, "stopped": stopped }))
    }

    /// Records a message, then queues it for every member it reaches. Sent
    /// again with the same `message_id` or `client_id`, it only finishes what
    /// was missing.
    fn room_send(&self, params: Params) -> Reply {
        params.only(&["room", "text", "from", "hop", "turn_id", "message_id", "client_id", "keep_secret", "attachments"])?;
        let by_person = !params.has("from") || params.optional::<String>("from")?.as_deref() == Some(USER);
        if by_person {
            self.no_secret(&params)?;
        }
        let id = params.text("room")?;
        // Only the person attaches files to what is said in a room.
        let attachments = match by_person {
            true => {
                self.store().rooms.get(&id)?;
                self.attached(&params)?
            }
            false if params.has("attachments") => {
                let error = "only the person attaches files to a room's message; a bot puts a file into its own chat with attach";
                return Err(ServiceError::new("invalid", error));
            }
            false => Vec::new(),
        };
        let text = match attachments.is_empty() {
            true => params.text("text")?,
            false => params.optional("text")?.unwrap_or_default(),
        };
        let now = self.now();
        let given = params.optional::<String>("message_id")?;
        let new = NewRoomMessage {
            message_id: given.unwrap_or_else(|| new_message_id(now)),
            client_id: params.optional("client_id")?,
            from: params.optional("from")?.unwrap_or_else(|| USER.into()),
            text,
            hop: params.optional("hop")?.unwrap_or(0),
            turn_id: params.optional("turn_id")?,
            via: None,
            attachments,
        };
        validate_attached(&new.text, new.attachments.len(), MAX_TEXT_BYTES)?;
        for key in [Some(&new.message_id), new.client_id.as_ref(), new.turn_id.as_ref()] {
            key.map_or(Ok(()), |key| validate_message_id(key))?;
        }
        let at = Some(&new.from).filter(|from| *from != USER).and_then(|from| self.active_turn(from));
        let mut store = self.store();
        // A bot whose turn was stopped has nothing more to say for it.
        self.started_from(&mut store, &new.from, at)?;
        let (message, duplicate) = self.post(&mut store, &id, new)?;
        let messages = store.rooms.messages(&id)?.iter();
        let message = messages.rev().find(|m| m.message_id == message.message_id);
        let message = message_json(&store, message.expect("it was just recorded"))?;
        let of = |blocked: bool| {
            let targets = message["targets"].as_array().into_iter().flatten();
            targets.filter(move |t| (t["state"] == "blocked") == blocked).cloned().collect::<Vec<_>>()
        };
        Ok(json!({ "routed": of(false), "blocked": of(true), "message": message, "duplicate": duplicate }))
    }

    /// `true` for one that was there already.
    fn post(&self, store: &mut Store, id: &str, new: NewRoomMessage) -> Result<(RoomMessage, bool), ServiceError> {
        self.post_at(store, id, new, None)
    }

    /// The same for what a bot said in the turn that `at` began, which may
    /// be over by now: what it reaches belongs to that turn's work.
    fn post_at(&self, store: &mut Store, id: &str, new: NewRoomMessage, at: Option<&str>) -> Result<(RoomMessage, bool), ServiceError> {
        let known = store.rooms.known(id, &new)?.cloned();
        let duplicate = known.is_some();
        let message = match known {
            Some(message) => message,
            None => {
                let message = store.rooms.post(id, new, self.now())?;
                // The room's own chat shows it. Its log stays what counts.
                if let Err(e) = store.timeline.mirror_room(id, &message) {
                    eprintln!("nightherd-botd: cannot add to the timeline of the room {id}: {e}");
                }
                // A bot addresses the person: they are told.
                if message.mentions.user && message.from != USER {
                    let entry = crate::timeline::message_entry(&message.message_id);
                    self.mentioned(&message.from, Some(id), &message.text, Some(entry));
                }
                message
            }
        };
        for target in message.targets.iter().filter(|t| t.missing()) {
            self.route_at(store, id, &message.message_id, &target.bot, at)?;
        }
        Ok((message, duplicate))
    }

    /// Queues one target's delivery, under a key that makes doing it twice harmless.
    fn route(&self, store: &mut Store, room: &str, message_id: &str, bot: &str) -> io::Result<()> {
        self.route_at(store, room, message_id, bot, None)
    }

    /// `at`: the message that began the turn in which the sender said it, if
    /// that is known better than by what the sender is at now.
    fn route_at(&self, store: &mut Store, room: &str, message_id: &str, bot: &str, at: Option<&str>) -> io::Result<()> {
        let now = self.now();
        let known = store.rooms.messages(room)?.iter().rfind(|m| m.message_id == message_id);
        let Some(message) = known.cloned() else {
            return Ok(());
        };
        let definition = store.rooms.get(room)?.clone();
        let outcome = if message.deleted {
            // Taken back before it could be queued: there is nothing to read.
            Err("the person deleted the message".into())
        } else if !definition.has(bot) {
            // Since the message was recorded.
            Err("the bot left the room".into())
        } else if let Err(e) = registry::load(&self.home, bot).map_err(ServiceError::from).and_then(|to| self.may_tell(store, &message.from, &to)) {
            Err(e.message)
        } else {
            let sender = Some(message.from.clone()).filter(|from| from != USER);
            let reply = self.room_reply(room, bot, &message);
            let attachments = message.attachments.clone();
            let new = NewMessage {
                bot: bot.to_owned(),
                kind: Kind::Room,
                from: message.from,
                text: store.rooms.prompt(room, message_id, bot, &reply)?,
                message_id: None,
                client_id: Some(delivery_key(&definition, message_id, bot)),
                trail: None,
                origin: None,
                hand_off: false,
            };
            // What a bot says in a room belongs to the turn it is at.
            let parent = sender.as_ref().and_then(|from| {
                let at = at.map(str::to_owned).or_else(|| self.active_turn(from));
                self.started_from(store, from, at).ok().flatten()
            });
            // And to the work that turn belongs to; else it begins in the room.
            let origin = match (&parent, &sender) {
                (Some(parent), _) => self.origin_of(store, parent),
                (None, Some(_)) => Some(work::Origin { origin_conv: crate::timeline::room_conv(room), work_tree: String::new() }),
                (None, None) => None,
            };
            let rootless = origin.as_ref().is_some_and(|origin| origin.work_tree.is_empty());
            let new = match rootless {
                // Its own beginning: named here, so that it can say so.
                true => {
                    let id = crate::store::new_message_id(now);
                    let origin = origin.map(|origin| work::Origin { work_tree: work::turn(bot, &id), ..origin });
                    NewMessage { message_id: Some(id), origin, ..new }
                }
                false => NewMessage { origin, ..new },
            };
            match store.enqueue_attached(new, attachments, now, MAX_TEXT_BYTES) {
                Ok((delivery, duplicate)) => {
                    if let (Some(parent), false) = (parent, duplicate) {
                        store.work.add(&work::turn(bot, &delivery.message_id), work::Kind::Request, bot, Some(parent), now)?;
                    }
                    Ok(delivery.message_id)
                }
                // It would be refused every time.
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => Err(e.to_string()),
                Err(e) => return Err(e),
            }
        };
        store.rooms.routed(room, message_id, bot, outcome, now)
    }

    fn room_history(&self, params: Params) -> Reply {
        params.only(&["room", "limit", "before"])?;
        let id = params.text("room")?;
        let limit = params.optional("limit")?.unwrap_or(DEFAULT_HISTORY);
        let before = params.optional::<u64>("before")?;
        let store = self.store();
        let room = store.rooms.get(&id)?;
        let older = store.rooms.messages(&id)?.iter();
        let older: Vec<_> = older.filter(|m| before.is_none_or(|before| m.seq < before)).collect();
        let page = older[older.len().saturating_sub(limit)..].iter();
        let mut page = page.map(|m| message_json(&store, m)).collect::<Result<Vec<_>, _>>()?;
        let room = room_json(&store, room)?;
        drop(store);
        if self.for_the_person(&params) {
            for message in &mut page {
                crate::timeline::hide_secrets(&mut message["text"]);
                hide_names(&mut message["attachments"]);
            }
        }
        Ok(json!({ "room": room, "messages": page }))
    }

    // Delivery

    /// Delivers the bot's next message if its terminal is idle or done. At most
    /// one: the prompt starts a turn, and the rest wait for its end. Only what
    /// the person writes goes to a bot at work in a terminal: typed at once
    /// where its harness takes that, and else after its work was stopped.
    pub fn flush_bot(&self, bot: &str, ignore_backoff: bool) -> Result<Flushed, ServiceError> {
        self.flush(bot, ignore_backoff, false)
    }

    /// `only_steer`: nothing is typed into a terminal unless its bot works.
    fn flush(&self, bot: &str, ignore_backoff: bool, only_steer: bool) -> Result<Flushed, ServiceError> {
        self.flush_after(bot, ignore_backoff, only_steer, Duration::ZERO)
    }

    /// The same, after a delivery to the bot that is under way, if that ends within `wait`.
    fn flush_after(&self, bot: &str, ignore_backoff: bool, only_steer: bool, wait: Duration) -> Result<Flushed, ServiceError> {
        let mut flushed = Flushed::new(bot, Outcome::Empty);
        // Held to the end: `bot.delete` takes the same slot, so the bot and the
        // message stay the ones looked up here.
        let slot = Flushing::begin(&self.flushing, bot).or_else(|| match wait.is_zero() {
            true => None,
            false => Flushing::wait(&self.flushing, bot, Instant::now() + wait),
        });
        let Some(_flushing) = slot else {
            flushed.outcome = Outcome::Busy;
            return Ok(flushed);
        };
        let Some(mut message) = self.store().head(bot).cloned() else {
            return Ok(flushed);
        };
        flushed.message_id = Some(message.message_id.clone());
        let config = registry::load(&self.home, bot)?;
        if let Some(driver) = config.driver.filter(|driver| driver.structured()) {
            return self.flush_session(&config, driver, ignore_backoff, flushed);
        }
        // A bot of an earlier build: now is when it is decided how it runs.
        let driver = self.launch_driver(&config)?;
        if driver.structured() {
            let config = registry::load(&self.home, bot)?;
            return self.flush_session(&config, driver, ignore_backoff, flushed);
        }

        let terminal = match self.find_terminal(bot) {
            Ok(terminal) => terminal,
            Err(e) => {
                flushed.outcome = Outcome::CoreUnavailable;
                flushed.error = Some(e.to_string());
                return Ok(flushed);
            }
        };
        // Work was stopped for a message of the person, and the terminal had to
        // end for it: that message is the next one, and says so.
        let owed = self.owed_redirect(bot).and_then(|id| {
            let known = self.store().get(bot, &id).filter(|m| m.state == State::Queued).cloned();
            if known.is_none() {
                self.redirect_owed(bot, None);
            }
            known
        });
        if let Some(owed) = &owed {
            message = owed.clone();
            flushed.message_id = Some(message.message_id.clone());
        }
        let waits = |message: &Message| !ignore_backoff && message.next_attempt_ms.is_some_and(|at| at > self.now());
        let Some(mut terminal) = terminal else {
            if waits(&message) {
                flushed.outcome = Outcome::Waiting;
                return Ok(flushed);
            }
            if only_steer {
                return Ok(flushed);
            }
            return self.start_for(&config, &message, flushed);
        };
        flushed.terminal = Some(terminal.clone());
        // When core cannot say, the next look asks again.
        if !terminal.status.ready() && self.lost_program(&config, &terminal).unwrap_or(false) {
            if waits(&message) {
                flushed.outcome = Outcome::Waiting;
                return Ok(flushed);
            }
            if only_steer {
                return Ok(flushed);
            }
            return self.start_for(&config, &message, flushed);
        }
        let known = self.terminal_known(&config);
        // What its program reports, or what the daemon makes of one that reports nothing.
        let view = self.look_at(&config, &known, &terminal);
        // Whether it goes into work under way, and whether that work was stopped for it.
        let (mut steered, mut redirected) = (false, false);
        if !view.status.ready() {
            // Only the person changes the direction of work under way.
            let person = match view.status {
                Status::Working => self.store().next_of_person(bot).cloned(),
                _ => None,
            };
            let Some(person) = person.filter(|person| !waits(person)) else {
                flushed.outcome = Outcome::NotReady;
                return Ok(flushed);
            };
            message = person;
            flushed.message_id = Some(message.message_id.clone());
            if known.steer_while_working {
                steered = true;
                // Typed whatever it is at.
                terminal.status = Status::Working;
            } else if matches!(self.core.read(&terminal.address, 0), Err(CoreError::Failed(_))) {
                // A core from before it could stop work and show that it stopped:
                // nothing is ended for a message, which waits for the turn's end as it did.
                flushed.outcome = Outcome::NotReady;
                flushed.error = Some("this herdr-core cannot stop work under way; the message waits for the end of the turn".into());
                return Ok(flushed);
            } else {
                let stopped = self.stop_terminal(&config, true);
                let now = match stopped {
                    Ok(harness::Stopped::Killed) => None,
                    Ok(_) => self.find_terminal(bot).ok().flatten(),
                    Err(e) => {
                        flushed.outcome = Outcome::NotReady;
                        flushed.error = Some(e.message);
                        return Ok(flushed);
                    }
                };
                let Some(now) = now else {
                    // Its terminal had to end. The next look starts another one, which is told what was said,
                    // and that this message stopped its work.
                    self.redirect_owed(bot, Some(&message.message_id));
                    flushed.outcome = Outcome::NotReady;
                    return Ok(flushed);
                };
                terminal = now;
                flushed.terminal = Some(terminal.clone());
                redirected = true;
            }
        } else if only_steer {
            flushed.outcome = Outcome::NotReady;
            return Ok(flushed);
        } else if waits(&message) {
            flushed.outcome = Outcome::Waiting;
            return Ok(flushed);
        }

        // What it showed before, to tell later what it wrote after.
        let before = match steered {
            true => None,
            false => self.before_input(&config, &known, &terminal),
        };
        // A new terminal knows nothing of what was said in the one before.
        let recall = self.terminal_recall(bot, &message.message_id);
        let preface = {
            let now = self.now();
            let mut store = self.store();
            // Cancelled while the terminal was looked up.
            let known = store.get(bot, &message.message_id);
            if known.is_none_or(|m| m.state != State::Queued) {
                flushed.outcome = Outcome::Empty;
                return Ok(flushed);
            }
            // As it reads now: the person may have edited it while the terminal was looked up.
            message = store.change(bot, &message.message_id, Event::Delivering, now, |m| {
                m.state = State::Delivering;
                m.attempts += 1;
                m.next_attempt_ms = None;
                m.terminal = Some(terminal.address.clone());
            })?;
            self.preface(&mut store, &config, &terminal)
        };
        let (preface, told) = preface.unzip();
        let mut text = recall.map(|recall| recall + "\n\n").unwrap_or_default() + &preface.unwrap_or_default();
        let says_redirected = redirected || owed.is_some_and(|owed| owed.message_id == message.message_id);
        // What the turn is told beside the message, in a frame of its own
        // before it: where the files are that came with it, what happened to
        // earlier messages since its last turn, what still waits for the
        // person, and what is known that fits. A terminal, where every line
        // is typed and the person may read along, has the frame only when
        // there is one of these to say.
        let (files, _) = self.attachments_told(bot, &message, false);
        let since = self.since_told(bot, &message.message_id);
        let asks = matches!(message.kind, Kind::Message | Kind::Room | Kind::Choice | Kind::Dm | Kind::Question);
        let relevant = asks.then(|| self.relevant_memory(bot, &message.text)).flatten();
        let fitting = asks.then(|| self.fitting_skills(&config, &message.text)).flatten();
        let open = self.open_told(bot, &message);
        let time = time::local(self.now());
        let turn = TurnContext {
            time: &time,
            attachments: files.as_deref(),
            open: open.as_deref(),
            memory: relevant.as_deref(),
            skills: fitting.as_deref(),
            since: since.as_deref(),
            language: self.answer_in(bot, &message),
        };
        // The language alone is worth the frame only when the person changed it.
        let framed = turn.has_more() || turn.language.is_some_and(|language| self.language_changed(bot, &message, language));
        let frame = if framed { turn::envelope(&message, &turn) } else { String::new() };
        if says_redirected {
            text = text + harness::REDIRECTED + if frame.is_empty() { " " } else { "\n\n" };
        }
        text += &frame;
        text += &self.prompt(&message, &config);
        // What is too long to type is put into a file, and the file is named.
        let typed = match self.typed_for(&config, &terminal, &message, text, &mark(&message)) {
            Ok(typed) => typed,
            Err(e) => {
                let error = format!("cannot write the message to a file for the bot: {e}");
                self.fail(&message, &error, 0)?;
                flushed.outcome = Outcome::Failed;
                flushed.error = Some(error);
                return Ok(flushed);
            }
        };
        // The store is not locked meanwhile: hc waits for a person to finish typing.
        match self.core.send(&terminal, &typed) {
            Ok(()) => {
                flushed.outcome = Outcome::Delivered;
                if let Some(told) = told {
                    // Not remembered, it is only said once more.
                    let _ = context::told(&self.home, bot, &terminal.address, &told);
                }
                self.turn_began(bot, &terminal, &message, &typed, before, steered);
                self.record(&message, Event::Delivered, |m| {
                    m.state = State::Delivered;
                    m.last_error = None;
                })?;
                // The chat shows that the message took effect on the work under way.
                if steered {
                    self.steered(bot, &message.message_id, "steered");
                } else if says_redirected {
                    self.steered(bot, &message.message_id, "redirected");
                }
            }
            Err(CoreError::Failed(error)) => {
                self.fail(&message, &error, 0)?;
                flushed.outcome = Outcome::Failed;
                flushed.error = Some(error);
            }
            Err(CoreError::Unavailable(error) | CoreError::NotReady(error)) => {
                let at = self.now() + self.options.retry.defer_ms;
                self.record(&message, Event::Deferred, |m| {
                    m.state = State::Queued;
                    m.attempts -= 1;
                    m.next_attempt_ms = Some(at);
                    m.last_error = Some(error.clone());
                })?;
                flushed.outcome = Outcome::NotReady;
                flushed.error = Some(error);
            }
        }
        Ok(flushed)
    }

    /// What the bot reads. What another bot wrote says so, and what the person
    /// began with the name of a skill.
    fn prompt(&self, message: &Message, config: &BotConfig) -> String {
        match message.kind {
            Kind::Dm => format!("[dm from {}] {}", message.from, message.text),
            Kind::Question if message.hand_off => self.handed_over(message, config),
            Kind::Question => self.question(message, config),
            Kind::Message => self.started(&message.text, config).unwrap_or_else(|| message.text.clone()),
            Kind::Choice => self.answer(message),
            Kind::Room
            | Kind::Task
            | Kind::Routine
            | Kind::Channel
            | Kind::Reflection
            | Kind::Answer
            | Kind::Reply
            | Kind::Tool
            | Kind::Notice => message.text.clone(),
        }
    }

    /// The bot has no terminal. A program that keeps ending before it is ready
    /// uses up the message's attempts instead of being started forever.
    fn start_for(
        &self,
        config: &BotConfig,
        message: &Message,
        mut flushed: Flushed,
    ) -> Result<Flushed, ServiceError> {
        let started = if message.launches > message.attempts {
            let error = "the bot's program ended before it could take the message";
            Err(CoreError::Failed(error.into()))
        } else {
            // One that was to go on with a conversation and ended at once starts anew.
            self.terminal_gone(&config.id);
            self.ensure_terminal(config)
        };
        match started {
            Ok((terminal, _)) => {
                let address = terminal.address.clone();
                self.record(message, Event::TerminalStarted, |m| {
                    m.launches = m.attempts + 1;
                    m.terminal = Some(address);
                })?;
                flushed.outcome = Outcome::Starting;
                flushed.terminal = Some(terminal);
            }
            Err(CoreError::Failed(error)) => {
                self.fail(message, &error, 1)?;
                flushed.outcome = Outcome::Failed;
                flushed.error = Some(error);
            }
            Err(e) => {
                flushed.outcome = Outcome::CoreUnavailable;
                flushed.error = Some(e.to_string());
            }
        }
        Ok(flushed)
    }

    /// Counts `attempts` more and queues the message for later, or gives up on it.
    fn fail(&self, message: &Message, error: &str, attempts: u32) -> Result<(), ServiceError> {
        let retry = self.options.retry;
        let now = self.now();
        let known = self.store().get(&message.bot, &message.message_id).cloned();
        let attempts = known.map_or(0, |m| m.attempts) + attempts;
        let last = attempts >= retry.max_attempts;
        let event = if last { Event::Failed } else { Event::Retrying };
        self.record(message, event, |m| {
            m.attempts = attempts;
            m.last_error = Some(error.to_owned());
            if last {
                m.state = State::Failed;
                m.next_attempt_ms = None;
            } else {
                m.state = State::Queued;
                m.next_attempt_ms = Some(now + retry.backoff(attempts));
            }
        })
    }

    /// Records a change, unless the message was cancelled meanwhile. Fails if it
    /// is gone, so nothing is typed for it.
    fn record(
        &self,
        message: &Message,
        event: Event,
        change: impl FnOnce(&mut Message),
    ) -> Result<(), ServiceError> {
        let now = self.now();
        let mut store = self.store();
        let known = store.get(&message.bot, &message.message_id);
        if known.is_none_or(|m| m.state != State::Cancelled) {
            store.change(&message.bot, &message.message_id, event, now, change)?;
        }
        Ok(())
    }

    /// Looks at every waiting bot now and then until `stop`. Each bot has its
    /// own thread, so one whose person is typing doesn't hold up the others.
    pub fn run_flusher(self: &Arc<Self>, stop: &Arc<AtomicBool>) {
        let mut probed: Option<Instant> = None;
        while !stop.load(Ordering::Relaxed) {
            if probed.is_none_or(|at| at.elapsed() >= PROBE_INTERVAL) {
                self.probe_core();
                probed = Some(Instant::now());
            }
            self.tend_all();
            self.sessions_tend();
            self.connectors_tend();
            self.terminals_tend();
            self.stay_awake();
            self.routines_all(stop);
            self.channels_all();
            self.answers_all();
            self.work_tend();
            self.background_tend();
            self.maintenance_tend();
            let waiting = self.store().pending_bots();
            for bot in waiting {
                if self.flushing.taken(&bot) {
                    continue;
                }
                self.deliver_apart(bot);
            }
            let next = Instant::now() + self.options.flush_interval;
            while Instant::now() < next && !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50).min(self.options.flush_interval));
                // Answers and questions of the sessions do not wait for the next look.
                self.pump();
                self.deliver_hurried();
            }
        }
        self.hang_up_all();
        self.close_sessions();
        self.close_jobs();
        self.close_connectors();
        self.close_browsers();
        if let Some(hold) = &self.options.awake {
            let _ = hold(false);
        }
    }
}

impl Service {
    /// Delivers to the bots that were just written to. One whose delivery is
    /// under way is tried again when that is over, in the order of its queue.
    fn deliver_hurried(self: &Arc<Self>) {
        let ready: Vec<String> = {
            let mut hurried = self.hurried.lock().unwrap();
            let ready: Vec<String> = hurried.iter().filter(|bot| !self.flushing.taken(bot)).cloned().collect();
            hurried.retain(|bot| !ready.contains(bot));
            ready
        };
        for bot in ready {
            self.deliver_apart(bot);
        }
    }

    /// Has the background work begin at the daemon's next look instead of
    /// after the usual wait: the person set a model for the search by
    /// meaning, or a round made vectors and more are missing. Only a mark,
    /// so that whoever asks does not wait for the work.
    pub(crate) fn background_soon(&self) {
        self.background_looked_ms.store(0, Ordering::Relaxed);
    }

    /// The work that waits for a model, on a thread of its own and one at a
    /// time: the vectors of the search, summaries of conversations, and
    /// looking back at turns for what is worth remembering. No delivery
    /// waits for any of it.
    fn background_tend(self: &Arc<Self>) {
        let now = self.now();
        let last = self.background_looked_ms.load(Ordering::Relaxed);
        if now < last.saturating_add(BACKGROUND_LOOK_MS) && last != 0 {
            return;
        }
        if self.background.swap(true, Ordering::Relaxed) {
            return;
        }
        self.background_looked_ms.store(now.max(1), Ordering::Relaxed);
        let service = Arc::clone(self);
        let work = thread::Builder::new().name("nightherd-botd-background".into()).spawn(move || {
            service.search_embed();
            service.summaries_tend();
            service.memory_upkeep();
            service.background.store(false, Ordering::Relaxed);
        });
        if let Err(e) = work {
            self.background.store(false, Ordering::Relaxed);
            eprintln!("nightherd-botd: cannot start the background work: {e}");
        }
    }

    /// One delivery, which the daemon's look does not wait for.
    fn deliver_apart(self: &Arc<Self>, bot: String) {
        let service = Arc::clone(self);
        thread::spawn(move || match service.flush_bot(&bot, false) {
            // A missing or broken bot.json shows in `bot.list`, not here every tick.
            Err(e) if !["not_found", "bad_data"].contains(&e.code) => {
                eprintln!("nightherd-botd: cannot deliver to {bot}: {}", e.message);
            }
            _ => {}
        });
    }
}

/// Masks what looks like a secret in the names of a message's files, as its
/// text is masked for the person. Where the bytes are is left as it is.
fn hide_names(attachments: &mut Value) {
    for file in attachments.as_array_mut().into_iter().flatten() {
        crate::timeline::hide_secrets(&mut file["name"]);
    }
}

fn respond(reply: Reply) -> Response {
    match reply {
        Ok(body) => Response::ok(body),
        Err(e) => Response::err(e.code, e.message),
    }
}

/// The bots whose delivery slot is taken.
#[derive(Default)]
struct Slots {
    bots: Mutex<HashSet<String>>,
    freed: Condvar,
}

impl Slots {
    fn taken(&self, bot: &str) -> bool {
        self.bots.lock().unwrap().contains(bot)
    }
}

/// One bot's delivery slot, given back however the delivery ends. Deleting the
/// bot takes it too.
struct Flushing<'a> {
    slots: &'a Slots,
    bot: &'a str,
}

impl<'a> Flushing<'a> {
    fn begin(slots: &'a Slots, bot: &'a str) -> Option<Self> {
        let free = slots.bots.lock().unwrap().insert(bot.to_owned());
        // Lazy: a guard made for a taken slot would free it when dropped.
        free.then(|| Self { slots, bot })
    }

    /// Waits for the slot until `deadline`.
    fn wait(slots: &'a Slots, bot: &'a str, deadline: Instant) -> Option<Self> {
        let left = deadline.saturating_duration_since(Instant::now());
        let bots = slots.bots.lock().unwrap();
        let (mut bots, _) = slots
            .freed
            .wait_timeout_while(bots, left, |bots| bots.contains(bot))
            .unwrap();
        let free = bots.insert(bot.to_owned());
        free.then(|| Self { slots, bot })
    }
}

impl Drop for Flushing<'_> {
    fn drop(&mut self) {
        self.slots.bots.lock().unwrap().remove(self.bot);
        self.slots.freed.notify_all();
    }
}

fn apply_settings(config: &mut BotConfig, params: &Params) -> Result<(), ServiceError> {
    if let Some(harness) = params.optional("harness")? {
        config.harness = harness;
    }
    if params.has("driver") {
        config.driver = params.optional("driver")?;
    }
    if params.has("command") {
        config.command = params.optional("command")?;
    }
    if params.has("model") {
        config.model = params.optional("model")?;
    }
    if let Some(autonomy) = params.optional("autonomy")? {
        config.autonomy = autonomy;
        // Said now: an `ask` from here on is meant (see `autonomy_recover`).
        config.autonomy_settled = true;
    }
    if params.has("about") {
        config.about = params.optional::<String>("about")?.map(|about| about.trim().to_owned()).filter(|about| !about.is_empty());
    }
    if params.has("color") {
        config.color = params.optional("color")?;
    }
    if params.has("shape") {
        config.shape = params.optional("shape")?;
    }
    if params.has("reply_tools") {
        config.reply_tools = params.optional("reply_tools")?.unwrap_or(false);
    }
    if params.has("packs") {
        let packs = params.optional::<Vec<String>>("packs")?.unwrap_or_default();
        library::check(&packs, &config.packs, false)?;
        config.packs = packs;
        // Said now: a list without `core` from here on is meant (see `packs_recover`).
        config.packs_settled = true;
    }
    if let Some(updates) = params.optional("memory_updates")? {
        config.memory_updates = updates;
        // Said now: a `review` from here on is meant (see `memory_recover`).
        config.memory_settled = true;
    }
    if let Some(turns) = params.optional("reflect_every")? {
        config.reflect_every = turns;
    }
    if params.has("working_directory") {
        config.working_directory = params.optional::<PathBuf>("working_directory")?;
    }
    let labels = params.optional::<Map<String, Value>>("labels")?;
    for (key, value) in labels.unwrap_or_default() {
        match value {
            Value::Null => drop(config.labels.remove(&key)),
            Value::String(value) if value.is_empty() => drop(config.labels.remove(&key)),
            Value::String(value) => drop(config.labels.insert(key, value)),
            _ => {
                let error = format!("label {key:?} must be a string");
                return Err(ServiceError::new("invalid", error));
            }
        }
    }
    Ok(())
}

fn apply_room_settings(room: &mut Room, params: &Params) -> Result<(), ServiceError> {
    if params.has("default_host") {
        room.default_host = params.optional("default_host")?;
    }
    if let Some(hops) = params.optional("max_hops")? {
        room.max_hops = hops;
    }
    if let Some(replies) = params.optional("max_replies_per_turn")? {
        room.max_replies_per_turn = replies;
    }
    Ok(())
}

fn room_json(store: &Store, room: &Room) -> Reply {
    let mut json = to_json(room)?;
    let messages = store.rooms.messages(&room.id)?;
    json["message_count"] = json!(messages.len());
    json["last_message_at"] = json!(messages.last().map(|m| &m.created_at));
    json["last"] = json!(messages.last().map(|m| json!({ "from": m.from, "text": preview(&m.text), "at": m.created_at })));
    Ok(json)
}

/// A room message with each target's delivery as it is now.
fn message_json(store: &Store, message: &RoomMessage) -> Reply {
    let mut json = to_json(message)?;
    json["targets"] = message.targets.iter().map(|t| target_json(store, t)).collect();
    Ok(json)
}

/// `state` is the delivery's, else `blocked` (with a `reason`), `pending`
/// before it is queued, or `lost` when there is none.
fn target_json(store: &Store, target: &Target) -> Value {
    let delivery = target.delivery_id.as_ref().and_then(|id| store.get(&target.bot, id));
    let state = match delivery {
        Some(delivery) => json!(delivery.state),
        None if target.blocked.is_some() => json!("blocked"),
        None if target.missing() => json!("pending"),
        None => json!("lost"),
    };
    let mut json = json!({ "bot": target.bot, "state": state });
    if let Some(reason) = target.blocked {
        json["reason"] = json!(reason);
    }
    if let Some(id) = &target.delivery_id {
        json["delivery_id"] = json!(id);
    }
    let error = target.error.as_ref().or(delivery.and_then(|d| d.last_error.as_ref()));
    if let Some(error) = error {
        json["last_error"] = json!(error);
    }
    json
}

fn to_json(value: &impl Serialize) -> Reply {
    serde_json::to_value(value).map_err(|e| ServiceError::new("io", e.to_string()))
}

/// A request's parameters, and where the request came from. Null means left out.
struct Params<'a>(&'a Map<String, Value>, &'a Peer);

/// For what the daemon asks of itself.
static OWN: Peer = Peer::Local;

impl<'a> Params<'a> {
    /// Parameters that nobody outside sent.
    fn own(params: &'a Map<String, Value>) -> Self {
        Self(params, &OWN)
    }
}

impl Params<'_> {
    /// A misspelled name fails instead of being ignored. `caller` goes with
    /// every request: it says who asks, not what for.
    fn only(&self, known: &[&str]) -> Result<(), ServiceError> {
        let unknown = |key: &&String| *key != "caller" && !known.contains(&key.as_str());
        match self.0.keys().find(unknown) {
            Some(key) => Err(ServiceError::new(
                "invalid",
                format!("unknown parameter {key:?}; known: {}", known.join(", ")),
            )),
            None => Ok(()),
        }
    }

    fn has(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    fn optional<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, ServiceError> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|e| ServiceError::new("invalid", format!("{key}: {e}"))),
        }
    }

    fn text(&self, key: &str) -> Result<String, ServiceError> {
        self.optional(key)?
            .ok_or_else(|| ServiceError::new("invalid", format!("missing {key:?}")))
    }

    fn flag(&self, key: &str) -> Result<bool, ServiceError> {
        Ok(self.optional(key)?.unwrap_or(false))
    }
}
