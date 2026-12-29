//! Harnesses: the agent programs that bots run on.
//!
//! [`registry`] knows which there are. One with a protocol of its own runs as a
//! child process behind an adapter: [`claude`], [`codex`] or [`acp`]. Each turns
//! its protocol into the same [`Session`] and [`HarnessEvent`]s, and says in
//! [`Capabilities`] what it can do. The others run in a herdr-core terminal.
//!
//! Nothing here knows of bots, queues or chats.

use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Duration;

use crate::config::Autonomy;

pub mod acp;
pub mod child;
pub mod claude;
pub mod codex;
pub mod registry;
pub mod terminal;
mod rpc;
mod tracker;

/// How long a turn has to stop before a message that redirects it.
pub(crate) const REDIRECT_WAIT: Duration = Duration::from_secs(10);
/// Comes before a message that stopped a turn.
pub const REDIRECTED: &str = "[nightherd] This message came while you were working, and stopped you. Take it into account and carry on with your work:";
/// How long a harness may take to start, before it is given up.
pub(crate) const START_WAIT: Duration = Duration::from_secs(60);
/// A tool's output in an event is cut after this much; the harness has all of it.
const MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// What a session can do. What is missing the daemon makes up for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    /// Text arrives while it is written.
    pub streaming: bool,
    /// It says which tools it uses.
    pub tool_events: bool,
    pub images: ImageInput,
    pub steer: Steer,
    pub approvals: Approvals,
    pub resume: Resume,
    pub tools: ToolAccess,
    pub status: StatusSource,
    /// It confirms each message, instead of just beginning to work.
    pub input_ack: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageInput {
    Inline,
    /// It is told where the file is.
    FilePath,
}

/// What becomes of a message to a harness that works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Steer {
    /// It takes it in and goes on.
    Native,
    /// Its turn is stopped, and the message begins another.
    InterruptAndRedirect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Approvals {
    /// It asks the daemon, and waits for [`Session::decide`].
    Inline,
    /// It asks in its terminal, and it is known which keys answer it.
    TerminalKeys,
    TerminalOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resume {
    /// By the handle of the session.
    Native,
    /// A new session is told what was said before.
    Summary,
}

/// How it gets at the daemon's tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccess {
    Mcp,
    Cli,
    /// By blocks in its answer.
    Blocks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSource {
    Reported,
    /// The daemon follows the turns itself.
    Tracked,
    /// From a screen that stands still.
    Inferred,
}

/// What a session is started with.
#[derive(Clone, Debug)]
pub struct SessionSpec {
    /// Whose session it is; names the files written for it.
    pub bot: String,
    /// The harness's id in the registry.
    pub harness: String,
    /// The program and what makes it speak its protocol.
    pub argv: Vec<String>,
    /// More arguments, such as what the bot may use without asking.
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub model: Option<String>,
    /// Said in the harness's own terms, the same as in a terminal.
    pub autonomy: Autonomy,
    pub prompt: Option<SystemPrompt>,
    /// The daemon's tools.
    pub mcp: Option<McpServer>,
    /// The [`Session::handle`] of the conversation to go on with.
    pub resume: Option<String>,
    /// On top of the daemon's own environment.
    pub env: BTreeMap<String, String>,
    /// A private folder for files that the harness reads when it starts.
    pub files: PathBuf,
}

/// The same text twice: some harnesses take it, others a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemPrompt {
    pub text: String,
    pub file: PathBuf,
}

/// How to start an MCP server that speaks over its standard streams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// An image that comes with a message, for a session whose capabilities say
/// [`ImageInput::Inline`]. Its file has a name that ends as its kind does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    /// The bot's own copy (see `blobs`), which the bot can reach.
    pub path: PathBuf,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime: String,
    /// What the bytes that were given hash to.
    pub sha256: String,
}

impl Image {
    /// The image itself as base64, for a protocol that takes it in the
    /// message. Only the bytes that were given: a link or another file that
    /// was put in the copy's place since is not read into a message.
    fn encoded(&self) -> Result<String, HarnessError> {
        let bytes = crate::blobs::read_given(&self.path, &self.sha256).map_err(|e| {
            HarnessError::Invalid(format!("cannot read the image {}: {e}", self.path.display()))
        })?;
        Ok(crate::blobs::base64(&bytes))
    }
}

/// Why a session that is only told where files are was given an image.
fn takes_no_images() -> HarnessError {
    HarnessError::Invalid("this harness takes no images in a message".into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Working,
    /// Needs the person: an approval or an answer.
    Waiting,
    /// Its last turn failed. It still takes messages.
    Error,
    Exited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed(String),
}

/// What happens in a session, in order. A turn that a message began has the id
/// of the message. Each `TurnStarted` has one `TurnEnded`, and `Exited` is last.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HarnessEvent {
    /// The harness has the message.
    Accepted {
        message_id: String,
    },
    TurnStarted {
        turn: String,
    },
    TextDelta {
        part: String,
        text: String,
    },
    /// All of a part, also if its turn was cut short: then it is `partial`.
    TextDone {
        part: String,
        text: String,
        partial: bool,
    },
    ToolStarted {
        call: String,
        name: String,
        args: Value,
    },
    ToolDone {
        call: String,
        ok: bool,
        output: String,
    },
    /// Waits for [`Session::decide`], at the latest until its turn ends.
    ApprovalRequested {
        req: String,
        tool: String,
        args: Value,
        reason: Option<String>,
    },
    QuestionAsked {
        req: String,
        questions: Vec<Value>,
    },
    Status {
        status: SessionStatus,
        detail: Option<String>,
    },
    /// What a turn took. `input` has what came from a cache, too.
    Usage {
        input: u64,
        output: u64,
        cost_usd: Option<f64>,
    },
    TurnEnded {
        turn: String,
        outcome: Outcome,
    },
    /// It made its conversation shorter: what it was told in messages may be gone.
    Compacted,
    Exited {
        code: Option<i32>,
    },
}

/// The person's answer to one request, and to nothing after it.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Allow,
    Deny {
        reason: Option<String>,
    },
    /// To a question: what was picked or written, by the question's text. Several
    /// answers to one question are a list.
    Answer(Map<String, Value>),
}

/// How the work came to a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stopped {
    /// Nothing was under way.
    Idle,
    /// The harness ended its turn. The session goes on.
    Turn,
    /// It did not in time, so its processes were ended. The session can be resumed.
    Killed,
}

#[derive(Debug)]
pub enum HarnessError {
    /// Its program could not be started, or gave up before it was ready.
    Start(String),
    /// The conversation to resume is gone, or it cannot resume at all.
    CannotResume(String),
    /// It works. Steer it, or wait.
    Busy,
    /// Its process has ended.
    Exited,
    /// Nobody waits for this decision any more.
    NotWaiting(String),
    /// What was asked for makes no sense here.
    Invalid(String),
    /// Something may still run.
    StillRunning,
    Io(io::Error),
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Start(why) => write!(f, "the harness did not start: {why}"),
            Self::CannotResume(why) => write!(f, "the session cannot be resumed: {why}"),
            Self::Busy => f.write_str("the harness is at work"),
            Self::Exited => f.write_str("the harness has ended"),
            Self::NotWaiting(req) => write!(f, "nothing waits for a decision on {req:?}"),
            Self::Invalid(why) => f.write_str(why),
            Self::StillRunning => f.write_str("the harness could not be stopped"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for HarnessError {}

impl From<io::Error> for HarnessError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// How to run one kind of harness.
pub trait HarnessAdapter: Send + Sync {
    /// What its sessions can do at best. [`Session::capabilities`] is exact.
    fn capabilities(&self) -> Capabilities;

    /// Starts a session, or goes on with `spec.resume`, and returns once it takes
    /// messages. Its events go to `events`; dropping the receiver does no harm.
    fn open(
        &self,
        spec: &SessionSpec,
        events: Sender<HarnessEvent>,
    ) -> Result<Box<dyn Session>, HarnessError>;
}

/// A conversation with a harness in a process of its own. Dropping it ends the process.
pub trait Session: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    /// Begins a turn. What goes wrong from then on ends the turn, as an event.
    fn send(&self, message_id: &str, text: &str) -> Result<(), HarnessError>;

    /// Changes the direction of the work under way, or begins a turn when there is
    /// none. With [`Steer::InterruptAndRedirect`] this waits for the turn to stop.
    fn steer(&self, message_id: &str, text: &str) -> Result<(), HarnessError>;

    /// As [`Session::send`], with images that the harness sees beside the
    /// text. Only a session that takes them inline does; any other refuses,
    /// so that none is lost without a word.
    fn send_with(&self, message_id: &str, text: &str, images: &[Image]) -> Result<(), HarnessError> {
        match images {
            [] => self.send(message_id, text),
            _ => Err(takes_no_images()),
        }
    }

    /// As [`Session::steer`], with images.
    fn steer_with(&self, message_id: &str, text: &str, images: &[Image]) -> Result<(), HarnessError> {
        match images {
            [] => self.steer(message_id, text),
            _ => Err(takes_no_images()),
        }
    }

    /// Returns only once the work has stopped: after `deadline` by ending the
    /// harness and all it started.
    fn interrupt(&self, deadline: Duration) -> Result<Stopped, HarnessError>;

    fn decide(&self, req: &str, decision: Decision) -> Result<(), HarnessError>;

    fn status(&self) -> SessionStatus;

    /// What to resume the conversation with. None until there is something in it.
    fn handle(&self) -> Option<String>;

    /// The harness's process. What calls the daemon from below it is the bot's.
    fn pid(&self) -> Option<u32> {
        None
    }

    /// Lets it end by itself, and sees to it that it does.
    fn close(&self) -> Result<(), HarnessError>;
}

/// The start of a text, cut between characters.
fn clipped(text: &str) -> String {
    if text.len() <= MAX_OUTPUT_BYTES {
        return text.to_owned();
    }
    format!("{}…", &text[..text.floor_char_boundary(MAX_OUTPUT_BYTES)])
}

/// The text of content blocks as MCP, ACP and claude have them, or of a plain string.
fn plain_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts = blocks.iter().filter_map(|block| block["text"].as_str());
            texts.collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}
