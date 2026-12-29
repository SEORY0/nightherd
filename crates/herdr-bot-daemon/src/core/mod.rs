//! What the daemon needs from herdr-core, behind a trait so everything above
//! it runs without one. [`hc::HcCli`] is the real backend.

use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub mod hc;
pub mod memory;

/// `herdr.bot=<id>` marks a bot's terminal.
pub const BOT_LABEL: &str = "herdr.bot";
/// `herdr.task=<id>` marks a subagent's terminal.
pub const TASK_LABEL: &str = "herdr.task";
/// Terminals a client starts begin as seen (docs/labels.md).
pub const SEEN_LABEL: &str = "herdr.seen";
/// `herdr.botd=<instance>` marks the daemon's own terminal.
pub const DAEMON_LABEL: &str = "herdr.botd";

/// The status word a terminal's program reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Working,
    Blocked,
    Done,
    Idle,
    /// Needs a person, like `blocked`.
    Error,
    /// It reports nothing: still starting, not an agent, or a plain shell that
    /// core put in place of a lost program.
    Unknown,
}

impl Status {
    pub fn from_word(word: Option<&str>) -> Self {
        match word {
            Some("working") => Status::Working,
            Some("blocked") => Status::Blocked,
            Some("done") => Status::Done,
            Some("idle") => Status::Idle,
            Some("error") => Status::Error,
            _ => Status::Unknown,
        }
    }

    /// Whether typing a prompt now interrupts nothing.
    pub fn ready(self) -> bool {
        matches!(self, Status::Idle | Status::Done)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Terminal {
    pub address: String,
    pub status: Status,
}

/// What a program says of its work beside the status word (one OSC 7501
/// record), and which process it is. Older cores tell less of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// It reported a status at least once. One that never did is followed by
    /// the daemon itself (see `harness::terminal`).
    pub reported: bool,
    /// `permission`, `question` or `auth`, when it is blocked and said which.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 0 to 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// The terminal's first process on this machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// What a terminal shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Screen {
    pub text: String,
    /// False when part of what was asked for may be missing.
    pub complete: bool,
}

/// What came of pressing the stop key, as core saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Interrupted {
    /// It left `working`, or a shell got its prompt back.
    Stopped,
    /// Its program ended.
    Exited,
    StillWorking,
    /// It reports no status, so core cannot tell.
    Unknown,
}

/// How a wait for a terminal ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waited {
    /// False when the time ran out: it still runs.
    pub ended: bool,
    /// `status`, `exit`, `output` or `timeout`.
    pub reason: String,
    pub status: Status,
}

/// More about one terminal: enough to tell whose it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalRecord {
    pub labels: BTreeMap<String, String>,
    /// The terminal it was started from.
    pub parent: Option<String>,
    /// A plain shell waits in it with nothing running, as after a reboot: core
    /// keeps the terminal, but not the program.
    pub bare_shell: bool,
    pub status: Status,
    pub report: Report,
}

/// Whether this starts nothing but a shell.
pub fn is_bare_shell(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else { return false };
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program).trim_start_matches('-');
    let name = name.strip_suffix(".exe").unwrap_or(name);
    ["sh", "bash", "zsh", "fish", "dash", "ksh", "nu", "pwsh", "powershell", "cmd"].contains(&name)
        && args.iter().all(|arg| ["-l", "-i", "-li", "-il", "--login", "-NoLogo"].contains(&arg.as_str()))
}

/// A live terminal as [`CoreClient::watch`] shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub address: String,
    pub status: Status,
    pub labels: BTreeMap<String, String>,
}

/// What happens to terminals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    /// All there are, at the start and after some events were missed.
    Snapshot(Vec<Seen>),
    Started(Seen),
    Status { address: String, status: Status },
    /// All labels it has now.
    Labels { address: String, labels: BTreeMap<String, String> },
    Exited { address: String, reason: String, exit_code: Option<i64> },
    Removed { address: String },
}

/// A program to start in a terminal of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Launch {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub labels: BTreeMap<String, String>,
    /// Core brings the terminal back after a crash or reboot.
    pub keep: bool,
    /// The terminal it belongs to, and ends with unless it outlives that.
    pub parent: Option<String>,
    pub outlive_parent: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CoreInfo {
    pub hc: PathBuf,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreError {
    /// No hc, no running core, or it can't take the call now. Nothing happened.
    Unavailable(String),
    /// The terminal can't take a prompt now. Nothing was typed.
    NotReady(String),
    /// The call failed.
    Failed(String),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (CoreError::Unavailable(message)
        | CoreError::NotReady(message)
        | CoreError::Failed(message)) = self;
        f.write_str(message)
    }
}

impl std::error::Error for CoreError {}

/// For what a core cannot do: an older one, or a stand-in. Nothing happened.
fn unsupported(what: &str) -> CoreError {
    CoreError::Failed(format!("this herdr-core cannot {what}"))
}

/// The process of a terminal on this machine, with the terminal's labels.
pub type Process = (u32, BTreeMap<String, String>);

pub trait CoreClient: Send + Sync {
    /// Whether core can be reached, without starting it.
    fn probe(&self) -> Result<CoreInfo, CoreError>;
    /// The live terminal on this machine with this label.
    fn find(&self, label: &str, value: &str) -> Result<Option<Terminal>, CoreError>;
    /// One terminal by its address, also a finished one.
    fn get(&self, address: &str) -> Result<Option<TerminalRecord>, CoreError>;
    /// Starts a program and returns its terminal's address.
    fn start(&self, launch: &Launch) -> Result<String, CoreError>;
    /// Types `text` and submits it, unless the program is busy.
    fn send(&self, terminal: &Terminal, text: &str) -> Result<(), CoreError>;
    fn kill(&self, address: &str) -> Result<(), CoreError>;
    /// The process of each live terminal, with the terminal's labels, where
    /// core tells it. What runs in a terminal descends from that process.
    fn processes(&self) -> Result<Vec<Process>, CoreError> {
        Ok(Vec::new())
    }
    /// The screen of a terminal, and `lines` of what scrolled off above it.
    fn read(&self, _address: &str, _lines: usize) -> Result<Screen, CoreError> {
        Err(unsupported("read a terminal's screen"))
    }
    /// Presses keys by their names, such as `esc` or `ctrl+c`, also while the program works.
    fn keys(&self, _address: &str, _keys: &[String]) -> Result<(), CoreError> {
        Err(unsupported("press keys"))
    }
    /// Presses the program's stop key and watches for up to `timeout` what comes of it.
    fn interrupt(&self, _address: &str, _timeout: Duration) -> Result<Interrupted, CoreError> {
        Err(unsupported("interrupt a program"))
    }
    /// Waits until the program stops working, or prints `output`, for up to `timeout`.
    fn wait(&self, _address: &str, _output: Option<&str>, _timeout: Duration) -> Result<Waited, CoreError> {
        Err(unsupported("wait for a terminal"))
    }
    /// Puts a copy of `file` beside the terminal, and says where it is as the
    /// terminal's machine sees it.
    fn put(&self, _address: &str, _file: &Path) -> Result<PathBuf, CoreError> {
        Err(unsupported("put a file beside a terminal"))
    }
    /// Passes on what happens until `each` returns `false` or core goes away.
    /// Now and then `each` gets nothing, so that it can end this.
    fn watch(&self, _each: &mut dyn FnMut(Option<CoreEvent>) -> bool) -> Result<(), CoreError> {
        Err(CoreError::Unavailable("this core tells of nothing".into()))
    }
}
