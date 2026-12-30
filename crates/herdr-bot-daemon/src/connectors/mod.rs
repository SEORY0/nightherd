//! Plugins: what connects a bot to something outside, such as a mail account
//! or an MCP server of the person's own.
//!
//! A plugin is a folder `<home>/.state/plugins/<id>/`:
//!
//! - `plugin.json`: its name and what it is.
//! - `connector.json`: how its server is reached. An MCP server over HTTP
//!   (`url`), one that is started as a program and spoken to on its standard
//!   input and output (`command`, `env`), or an adapter built into the daemon
//!   (`adapter`); and how it is signed in to (`auth`).
//! - `policy.json`: what each of its tools may do without the person (see
//!   [`Grade`]), and what a tool that is not named there counts as.
//! - `status.json`: whether it is connected, and the tools its server listed
//!   then.
//!
//! The plugins that come with Nightherd (see `builtin`) are there without a
//! folder. Their `plugin.json` and `connector.json` are written for whoever
//! reads them, and what counts is what this build says; their `policy.json`
//! holds only what the person changed.
//!
//! No file here has a secret. A token is in the vault under a name such as
//! `connector.<id>.token`, and the files only say that name. What a bot may do
//! with a plugin is decided in `service::connectors`, where every call passes.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;

use crate::files::write_atomic;
use crate::guard::{self, Risk};
use crate::paths::BotHome;
use crate::store::create_private_dir;

pub mod builtin;
pub mod mcp;
pub mod oauth;
pub mod result;

/// Between a plugin's id and the name of one of its tools: `gmail__get_draft`.
pub const SEPARATOR: &str = "__";
/// A plugin whose files cannot be read: its id, and why.
pub type Unread = (String, String);
/// So many plugins a home has at most.
pub const MAX_PLUGINS: usize = 64;
/// So many tools of one server are kept and offered.
pub const MAX_TOOLS: usize = 200;
/// What is kept of what a server says about a tool.
pub const MAX_DESCRIPTION_BYTES: usize = 2 * 1024;
pub const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_ID_BYTES: usize = 32;
const MAX_NAME_BYTES: usize = 80;
const MAX_URL_BYTES: usize = 2 * 1024;
const MAX_WORDS: usize = 64;
const MAX_WORD_BYTES: usize = 4 * 1024;
const MAX_VARIABLES: usize = 32;
/// Ids that would read as the daemon's own tools.
const RESERVED: [&str; 4] = ["herdr", "nightherd", "nightherd-botd", "mcp"];

/// What a tool may do without the person (design 6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grade {
    /// It only looks. Run at once.
    Read,
    /// It prepares something that nobody else sees yet. Run at once.
    Draft,
    /// It changes something. Run when the safety review lets it through.
    Write,
    /// It sends something in the person's name. Never offered to a bot: the
    /// daemon calls it when the person sends a draft.
    Send,
    /// It cannot be taken back. The person is asked each time.
    Destroy,
    /// Not offered to anybody.
    Blocked,
    /// Nobody said yet what it does: the person is asked each time.
    Ask,
}

pub const GRADES: [&str; 7] = [
    "read", "draft", "write", "send", "destroy", "blocked", "ask",
];

impl Grade {
    pub fn word(self) -> &'static str {
        match self {
            Grade::Read => "read",
            Grade::Draft => "draft",
            Grade::Write => "write",
            Grade::Send => "send",
            Grade::Destroy => "destroy",
            Grade::Blocked => "blocked",
            Grade::Ask => "ask",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        serde_json::from_value(Value::String(word.to_owned())).ok()
    }

    /// Whether a bot is shown a tool of this grade at all.
    pub fn offered(self) -> bool {
        !matches!(self, Grade::Send | Grade::Blocked)
    }

    /// Whether it changes anything outside: all but looking.
    pub fn changes(self) -> bool {
        self != Grade::Read
    }
}

/// `plugin.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// `custom` for a server the person added themselves, `builtin` for one
    /// that comes with the app.
    #[serde(default)]
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Fields this build doesn't know, kept when the file is rewritten.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Custom,
    Builtin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// An MCP server at a URL (streamable HTTP).
    Http,
    /// An MCP server that is a program, spoken to in lines of JSON.
    Stdio,
    /// Code of the daemon's own that wraps a service's API.
    Builtin,
}

impl Transport {
    pub fn word(self) -> &'static str {
        match self {
            Transport::Http => "http",
            Transport::Stdio => "stdio",
            Transport::Builtin => "builtin",
        }
    }
}

/// One variable of the environment a stdio server is started with. Its value
/// is said here, or it is a secret of the vault, by name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The name of a secret in the vault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    #[default]
    None,
    /// A token that the person pastes once.
    Bearer,
    /// A sign-in in the person's browser; the daemon renews the token.
    Oauth,
}

impl AuthKind {
    pub fn word(self) -> &'static str {
        match self {
            AuthKind::None => "none",
            AuthKind::Bearer => "bearer",
            AuthKind::Oauth => "oauth",
        }
    }
}

/// How a server is signed in to. Only names of secrets, never one.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Auth {
    #[serde(default)]
    pub kind: AuthKind,
    /// The name in the vault of the token that goes with each request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// For a stdio server: the variable it reads its token from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// What a sign-in needs beside that (see the built-in connectors).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `connector.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connector {
    pub id: String,
    pub transport: Transport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The program of a stdio server and its arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// All of the environment such a program gets, beside what any program
    /// needs to run at all (see `mcp::BASE_VARIABLES`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<Variable>,
    /// Headers that go with each request to an HTTP server. Not for secrets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Which built-in adapter, for `builtin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default)]
    pub auth: Auth,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `policy.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    /// What a tool counts as that is not in `tools`.
    #[serde(default = "ask")]
    pub default_grade: Grade,
    /// The grade of each tool that somebody decided about: the person, or
    /// whoever wrote a built-in plugin.
    #[serde(default)]
    pub tools: BTreeMap<String, Grade>,
    /// Whether its tools that only read also run in a turn that somebody
    /// outside began. Off unless the person says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outside_reads: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn ask() -> Grade {
    Grade::Ask
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            default_grade: Grade::Ask,
            tools: BTreeMap::new(),
            outside_reads: false,
            extra: Map::new(),
        }
    }
}

impl Policy {
    /// What `tool` counts as, and whether somebody said so for this tool.
    pub fn grade(&self, tool: &str) -> (Grade, bool) {
        match self.tools.get(tool) {
            Some(grade) => (*grade, true),
            None => (self.default_grade, false),
        }
    }
}

/// One tool as its server listed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default = "any_object", rename = "inputSchema")]
    pub input_schema: Value,
    /// What the server itself says the tool does. A hint for the person who
    /// grades it, and nothing that decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Grade>,
}

fn any_object() -> Value {
    serde_json::json!({ "type": "object" })
}

/// `status.json`: what is known of the connection.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_at: Option<String>,
    /// Why the last try to reach it failed. Never with a secret in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// What the server calls itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_at: Option<String>,
    #[serde(default)]
    pub tools: Vec<ToolInfo>,
    /// Tools the server listed that cannot be offered: a name that no harness
    /// takes, or more than [`MAX_TOOLS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// For a plugin that is signed in to with the browser: where its tokens
    /// are from and how long they hold. The tokens are in the vault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signin: Option<SignedIn>,
}

/// What is known of a sign-in, beside the tokens themselves.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SignedIn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Where the refresh token is taken to: the endpoint that gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// When the access token ends, in milliseconds since 1970, if the
    /// service said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// The tokens are no longer taken and cannot be renewed: the person
    /// has to sign in again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_signin: bool,
}

/// All that is kept of one plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct Plugin {
    pub manifest: Manifest,
    pub connector: Connector,
    pub policy: Policy,
    pub status: Status,
}

impl Plugin {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    /// Whether the person has to sign in again before it can be used.
    pub fn needs_signin(&self) -> bool {
        self.status.signin.as_ref().is_some_and(|signin| signin.needs_signin)
    }

    /// Whether its tools can be called now.
    pub fn usable(&self) -> bool {
        self.status.connected && !self.needs_signin()
    }

    /// The tools a bot is shown: those its server listed, without the grades
    /// that are never a bot's.
    pub fn offered(&self) -> impl Iterator<Item = (&ToolInfo, Grade, bool)> {
        let graded = self.status.tools.iter().map(|tool| {
            let (grade, confirmed) = self.policy.grade(&tool.name);
            (tool, grade, confirmed)
        });
        graded.filter(|(_, grade, _)| grade.offered())
    }
}

/// The name in the vault of a secret of a plugin: `connector.<id>.<what>`.
pub fn secret_name(id: &str, what: &str) -> String {
    format!("connector.{id}.{what}")
}

/// Every name in the vault that is this plugin's.
pub fn is_secret_of(id: &str, name: &str) -> bool {
    name.strip_prefix("connector.")
        .and_then(|rest| rest.strip_prefix(id))
        .is_some_and(|rest| rest.starts_with('.'))
}

/// A tool's whole name as a bot calls it.
pub fn tool_name(plugin: &str, tool: &str) -> String {
    format!("{plugin}{SEPARATOR}{tool}")
}

/// The plugin and the tool of a whole name. None for a name that is no
/// connector's, such as one of the daemon's own tools.
pub fn split_name(name: &str) -> Option<(&str, &str)> {
    let (plugin, tool) = name.split_once(SEPARATOR)?;
    (validate_id(plugin).is_ok() && !tool.is_empty()).then_some((plugin, tool))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// An id is a short word: lowercase letters, digits and `-`. No `_`, so that
/// `<id>__<tool>` is split in one way only.
pub fn validate_id(id: &str) -> io::Result<()> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !id.ends_with('-');
    if !ok {
        return Err(invalid(format!(
            "invalid id {id:?}: use 1-{MAX_ID_BYTES} lowercase letters, digits or '-', beginning with a letter or digit"
        )));
    }
    if RESERVED.contains(&id) {
        return Err(invalid(format!(
            "{id:?} is a name of Nightherd's own; pick another id"
        )));
    }
    Ok(())
}

/// Whether a harness takes this as part of a tool's name.
pub fn usable_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn variable_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// Why `text` cannot be written into a plugin's files: it looks like a secret.
fn no_secret(text: &str, what: &str) -> io::Result<()> {
    let found = guard::scan(text);
    if guard::has(&found, Risk::Secret) {
        return Err(invalid(format!(
            "{what} looks like it has a secret in it ({}). Secrets are kept in the vault, not in a plugin's files",
            guard::describe(&found)
        )));
    }
    Ok(())
}

/// The URL of an HTTP server, as it is kept. `https`, or `http` on this
/// machine only: a token must not cross a network in the clear.
pub fn validate_url(url: &str) -> io::Result<String> {
    if url.len() > MAX_URL_BYTES {
        return Err(invalid(format!("a URL has at most {MAX_URL_BYTES} bytes")));
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid(format!("{url:?} is not a URL")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid(
            "a URL here has no user name or password in it: a token is kept in the vault",
        ));
    }
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback(&parsed) => {}
        "http" => {
            return Err(invalid(
                "an MCP server elsewhere than on this machine is reached by https://, so that nobody on the way reads what is sent",
            ));
        }
        _ => {
            return Err(invalid(
                "the URL of an MCP server begins with https:// (or http:// on this machine)",
            ));
        }
    }
    no_secret(url, "the URL")?;
    Ok(parsed.to_string())
}

/// Whether a URL leads to this machine.
pub fn is_loopback(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl Connector {
    /// Whether it says all that its transport needs, and nothing that is a secret.
    pub fn validate(&self) -> io::Result<()> {
        validate_id(&self.id)?;
        match self.transport {
            Transport::Http => {
                let Some(url) = &self.url else {
                    return Err(invalid("an http connector needs a url"));
                };
                validate_url(url)?;
                if !self.command.is_empty() || !self.env.is_empty() {
                    return Err(invalid(
                        "an http connector has no command and no environment",
                    ));
                }
            }
            Transport::Stdio => {
                if self.command.is_empty() || self.command[0].trim().is_empty() {
                    return Err(invalid(
                        "a stdio connector needs a command: the program and its arguments",
                    ));
                }
                if self.command.len() > MAX_WORDS
                    || self
                        .command
                        .iter()
                        .any(|word| word.len() > MAX_WORD_BYTES || word.contains('\0'))
                {
                    return Err(invalid(format!(
                        "a command has at most {MAX_WORDS} words of {MAX_WORD_BYTES} bytes"
                    )));
                }
                // An argument is seen by every program of the machine.
                for word in &self.command {
                    no_secret(word, "the command")?;
                }
                if self.url.is_some() || !self.headers.is_empty() {
                    return Err(invalid("a stdio connector has no url and no headers"));
                }
            }
            Transport::Builtin => {
                if self.adapter.as_deref().is_none_or(str::is_empty) {
                    return Err(invalid("a builtin connector names its adapter"));
                }
            }
        }
        if self.env.len() > MAX_VARIABLES {
            return Err(invalid(format!("at most {MAX_VARIABLES} variables")));
        }
        for (n, variable) in self.env.iter().enumerate() {
            if !variable_name(&variable.name) {
                return Err(invalid(format!(
                    "{:?} is no name of a variable",
                    variable.name
                )));
            }
            if self.env[..n]
                .iter()
                .any(|other| other.name == variable.name)
            {
                return Err(invalid(format!(
                    "the variable {} is named twice",
                    variable.name
                )));
            }
            match (&variable.value, &variable.secret) {
                (Some(value), None) => {
                    if value.len() > MAX_WORD_BYTES || value.contains('\0') {
                        return Err(invalid(format!(
                            "the value of {} is too long",
                            variable.name
                        )));
                    }
                    no_secret(
                        &format!("{}={value}", variable.name),
                        &format!("the value of {}", variable.name),
                    )?;
                    no_secret(value, &format!("the value of {}", variable.name))?;
                }
                (None, Some(secret)) => crate::vault::validate_name(secret)?,
                _ => {
                    return Err(invalid(format!(
                        "the variable {} has either a value or the name of a secret",
                        variable.name
                    )));
                }
            }
        }
        if self.headers.len() > MAX_VARIABLES {
            return Err(invalid(format!("at most {MAX_VARIABLES} headers")));
        }
        for (name, value) in &self.headers {
            let plain = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            let kept = [
                "authorization",
                "cookie",
                "proxy-authorization",
                "mcp-session-id",
                "mcp-protocol-version",
                "content-type",
                "accept",
                "host",
                "content-length",
            ];
            if !plain || kept.contains(&name.to_ascii_lowercase().as_str()) {
                return Err(invalid(format!(
                    "{name:?} cannot be set as a header here; a token is kept in the vault"
                )));
            }
            if value.len() > MAX_WORD_BYTES || value.chars().any(char::is_control) {
                return Err(invalid(format!(
                    "the header {name} is too long or not one line"
                )));
            }
            no_secret(&format!("{name}: {value}"), &format!("the header {name}"))?;
            no_secret(value, &format!("the header {name}"))?;
        }
        if let Some(secret) = &self.auth.secret {
            crate::vault::validate_name(secret)?;
        }
        match (self.auth.kind, self.transport) {
            (AuthKind::None, _) if self.auth.secret.is_some() => {
                Err(invalid("auth none has no secret"))
            }
            (AuthKind::Bearer | AuthKind::Oauth, _) if self.auth.secret.is_none() => Err(invalid(
                "auth names the secret in the vault that holds its token",
            )),
            (AuthKind::Bearer, Transport::Stdio)
                if !self.auth.env.as_deref().is_some_and(variable_name) =>
            {
                Err(invalid(
                    "a stdio server gets its token in a variable: say which (auth.env)",
                ))
            }
            (AuthKind::Oauth, Transport::Stdio) => Err(invalid(
                "a stdio server signs in by itself or with a token, not with oauth",
            )),
            (_, Transport::Http | Transport::Builtin) if self.auth.env.is_some() => {
                Err(invalid("only a stdio server gets its token in a variable"))
            }
            _ => Ok(()),
        }
    }

    /// The names of all secrets that this connector reads from the vault.
    pub fn secrets(&self) -> Vec<&str> {
        let variables = self
            .env
            .iter()
            .filter_map(|variable| variable.secret.as_deref());
        self.auth
            .secret
            .as_deref()
            .into_iter()
            .chain(variables)
            .collect()
    }

    /// Where it is, for a list: the URL, or the program.
    pub fn place(&self) -> String {
        match self.transport {
            Transport::Http => self.url.clone().unwrap_or_default(),
            Transport::Stdio => self.command.join(" "),
            Transport::Builtin => self.adapter.clone().unwrap_or_default(),
        }
    }
}

impl Manifest {
    pub fn validate(&self) -> io::Result<()> {
        validate_id(&self.id)?;
        let name = self.name.trim();
        if name.is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
            return Err(invalid(format!(
                "a plugin's name is one line of 1-{MAX_NAME_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

/// A server's list of tools as it is kept: names a harness takes, texts of
/// a bounded length, and at most [`MAX_TOOLS`]. With the names left out.
pub fn kept_tools(listed: &[Value]) -> (Vec<ToolInfo>, Vec<String>) {
    let (mut tools, mut skipped): (Vec<ToolInfo>, Vec<String>) = (Vec::new(), Vec::new());
    for tool in listed {
        let name = tool["name"].as_str().unwrap_or_default();
        let known = tools.iter().any(|other| other.name == name);
        if !usable_tool_name(name) || known || tools.len() >= MAX_TOOLS {
            if skipped.len() < MAX_TOOLS {
                let shown: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
                skipped.push(shown);
            }
            continue;
        }
        let description = tool["description"].as_str().unwrap_or_default();
        let description = &description[..description.floor_char_boundary(MAX_DESCRIPTION_BYTES)];
        let schema = &tool["inputSchema"];
        let fits = schema.is_object() && schema.to_string().len() <= MAX_SCHEMA_BYTES;
        let annotations = &tool["annotations"];
        let hint = if annotations["readOnlyHint"] == true {
            Some(Grade::Read)
        } else if annotations["destructiveHint"] == true {
            Some(Grade::Destroy)
        } else if annotations.is_object() {
            Some(Grade::Write)
        } else {
            None
        };
        tools.push(ToolInfo {
            name: name.to_owned(),
            description: description.to_owned(),
            input_schema: if fits { schema.clone() } else { any_object() },
            hint,
        });
    }
    (tools, skipped)
}

/// The plugins of a home, on disk.
#[derive(Clone, Debug)]
pub struct Plugins {
    dir: PathBuf,
    /// Other places for built-in plugins, for tests (see `builtin`).
    overrides: std::sync::Arc<builtin::Overrides>,
}

impl Plugins {
    pub fn new(home: &BotHome) -> Self {
        Self {
            dir: home.state_dir().join("plugins"),
            overrides: Default::default(),
        }
    }

    /// The same, with built-in plugins at other places.
    pub fn with(mut self, overrides: std::sync::Arc<builtin::Overrides>) -> Self {
        self.overrides = overrides;
        self
    }

    pub fn overrides(&self) -> &builtin::Overrides {
        &self.overrides
    }

    /// The built-in plugin `id`, unless the person has a server of their
    /// own under that id.
    fn builtin(&self, id: &str) -> Option<Plugin> {
        let plugin = builtin::plugin(id, &self.overrides)?;
        let own = fs::read_to_string(self.dir.join(id).join("plugin.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Manifest>(&text).ok())
            .is_some_and(|manifest| manifest.kind == Kind::Custom);
        (!own).then_some(plugin)
    }

    /// The built-in plugins that the person did nothing with yet.
    pub fn available(&self) -> Vec<Plugin> {
        let ids = builtin::IDS.into_iter().filter(|id| !self.exists(id));
        ids.filter_map(|id| self.builtin(id)).collect()
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    fn folder(&self, id: &str) -> io::Result<PathBuf> {
        validate_id(id)?;
        Ok(self.dir.join(id))
    }

    pub fn exists(&self, id: &str) -> bool {
        self.folder(id)
            .is_ok_and(|folder| folder.join("plugin.json").is_file())
    }

    /// The ids of all plugins, sorted. A folder that is none is left out.
    pub fn ids(&self) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let names = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok());
        let mut ids: Vec<_> = names.filter(|id| self.exists(id)).collect();
        ids.sort();
        Ok(ids)
    }

    /// Every plugin that can be read, and the ids of those that cannot with why.
    pub fn list(&self) -> io::Result<(Vec<Plugin>, Vec<Unread>)> {
        let (mut plugins, mut problems) = (Vec::new(), Vec::new());
        for id in self.ids()? {
            match self.load(&id) {
                Ok(plugin) => plugins.push(plugin),
                Err(e) => problems.push((id, e.to_string())),
            }
        }
        Ok((plugins, problems))
    }

    pub fn load(&self, id: &str) -> io::Result<Plugin> {
        let folder = self.folder(id)?;
        let builtin = self.builtin(id);
        let read = |name: &str| -> io::Result<Option<Value>> {
            match fs::read_to_string(folder.join(name)) {
                Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{name} of the plugin {id}: {e}"),
                    )
                }),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        };
        fn parsed<T: serde::de::DeserializeOwned>(
            id: &str,
            name: &str,
            value: Value,
        ) -> io::Result<T> {
            serde_json::from_value(value).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{name} of the plugin {id}: {e}"),
                )
            })
        }
        // What comes with Nightherd is what this build says, whatever a file
        // says: only the person's grades and the state of the connection are read.
        if let Some(mut plugin) = builtin {
            let changed = match read("policy.json")? {
                Some(policy) => Some(parsed(id, "policy.json", policy)?),
                None => None,
            };
            plugin.policy = builtin::policy(id, changed);
            let status = read("status.json")
                .ok()
                .flatten()
                .and_then(|status| serde_json::from_value(status).ok());
            plugin.status = status.unwrap_or_default();
            return Ok(plugin);
        }
        let Some(manifest) = read("plugin.json")? else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no plugin {id:?}"),
            ));
        };
        let manifest: Manifest = parsed(id, "plugin.json", manifest)?;
        let Some(connector) = read("connector.json")? else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the plugin {id} has no connector.json"),
            ));
        };
        let connector: Connector = parsed(id, "connector.json", connector)?;
        // The folder says which plugin it is, whatever its files say.
        if manifest.id != id || connector.id != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the files of the plugin {id} name another id"),
            ));
        }
        connector.validate()?;
        let policy = match read("policy.json")? {
            Some(policy) => parsed(id, "policy.json", policy)?,
            None => Policy::default(),
        };
        // What can be asked for again is not worth failing for.
        let status = read("status.json")
            .ok()
            .flatten()
            .and_then(|status| serde_json::from_value(status).ok());
        Ok(Plugin {
            manifest,
            connector,
            policy,
            status: status.unwrap_or_default(),
        })
    }

    fn write(&self, id: &str, name: &str, value: &impl Serialize) -> io::Result<()> {
        let folder = self.folder(id)?;
        create_private_dir(&folder)?;
        let put = |name: &str, value: Value| {
            let text = serde_json::to_string_pretty(&value).map_err(io::Error::other)?;
            write_atomic(&folder.join(name), format!("{text}\n").as_bytes())
        };
        // With the first thing kept of a built-in plugin its folder is one.
        if !folder.join("plugin.json").is_file()
            && let Some(plugin) = self.builtin(id)
        {
            put("connector.json", serde_json::to_value(&plugin.connector).map_err(io::Error::other)?)?;
            put("plugin.json", serde_json::to_value(&plugin.manifest).map_err(io::Error::other)?)?;
        }
        put(name, serde_json::to_value(value).map_err(io::Error::other)?)
    }

    /// Writes a new plugin, or all of one that is there.
    pub fn save(&self, plugin: &Plugin) -> io::Result<()> {
        plugin.manifest.validate()?;
        plugin.connector.validate()?;
        if plugin.connector.id != plugin.manifest.id {
            return Err(invalid("the connector is another plugin's"));
        }
        let id = plugin.id();
        if !self.exists(id) && self.ids()?.len() >= MAX_PLUGINS {
            return Err(invalid(format!(
                "there are {MAX_PLUGINS} plugins already; remove one first"
            )));
        }
        self.write(id, "connector.json", &plugin.connector)?;
        self.write(id, "policy.json", &plugin.policy)?;
        self.write(id, "status.json", &plugin.status)?;
        // Last: with it the folder is a plugin.
        self.write(id, "plugin.json", &plugin.manifest)
    }

    /// Of a built-in plugin only what the person changed is written, so
    /// that what a later build says of the other tools counts.
    pub fn save_policy(&self, id: &str, policy: &Policy) -> io::Result<()> {
        match self.builtin(id) {
            Some(_) => self.write(id, "policy.json", &builtin::changes(id, policy)),
            None => self.write(id, "policy.json", policy),
        }
    }

    pub fn save_status(&self, id: &str, status: &Status) -> io::Result<()> {
        self.write(id, "status.json", status)
    }

    /// `false` when there was none.
    pub fn remove(&self, id: &str) -> io::Result<bool> {
        let folder = self.folder(id)?;
        match fs::remove_dir_all(&folder) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn http(id: &str, url: &str) -> Connector {
        Connector {
            id: id.into(),
            transport: Transport::Http,
            url: Some(url.into()),
            command: Vec::new(),
            env: Vec::new(),
            headers: BTreeMap::new(),
            adapter: None,
            auth: Auth::default(),
            extra: Map::new(),
        }
    }

    #[test]
    fn names_split_in_one_way() {
        assert_eq!(split_name("gmail__get_draft"), Some(("gmail", "get_draft")));
        assert_eq!(split_name("my-notes__a__b"), Some(("my-notes", "a__b")));
        // The daemon's own tools, and what is no id.
        for name in [
            "ask_person",
            "list_bots",
            "__x",
            "Gmail__x",
            "a_b__x",
            "gmail__",
            "herdr__x",
        ] {
            assert_eq!(split_name(name), None, "{name}");
        }
        assert_eq!(tool_name("gmail", "get_draft"), "gmail__get_draft");
        assert!(is_secret_of("gmail", "connector.gmail.token"));
        assert!(
            !is_secret_of("gmail", "connector.gmail2.token")
                && !is_secret_of("gmail", "connector.gmail")
        );
    }

    #[test]
    fn a_connector_holds_names_of_secrets_and_never_one() {
        assert!(http("notes", "https://example.com/mcp").validate().is_ok());
        assert!(http("notes", "http://127.0.0.1:9/mcp").validate().is_ok());
        assert!(http("notes", "http://[::1]:9/mcp").validate().is_ok());
        // In the clear over a network, a file, a password in the URL.
        for url in [
            "http://example.com/mcp",
            "file:///etc/passwd",
            "https://me:pw@example.com/mcp",
            "nothing",
        ] {
            assert!(http("notes", url).validate().is_err(), "{url}");
        }
        let token = "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB";
        assert!(
            http("notes", &format!("https://example.com/mcp?key={token}"))
                .validate()
                .is_err()
        );
        let mut headed = http("notes", "https://example.com/mcp");
        headed.headers.insert("X-Team".into(), "blue".into());
        assert!(headed.validate().is_ok());
        headed
            .headers
            .insert("Authorization".into(), "Bearer x".into());
        assert!(headed.validate().is_err());
        let mut bearer = http("notes", "https://example.com/mcp");
        bearer.auth.kind = AuthKind::Bearer;
        assert!(bearer.validate().is_err());
        bearer.auth.secret = Some(secret_name("notes", "token"));
        assert!(bearer.validate().is_ok());
        assert_eq!(bearer.secrets(), ["connector.notes.token"]);
        let mut stdio = Connector {
            transport: Transport::Stdio,
            url: None,
            command: vec!["notes-mcp".into()],
            ..http("notes", "")
        };
        assert!(stdio.validate().is_ok());
        stdio.env.push(Variable {
            name: "NOTES_TOKEN".into(),
            value: Some(token.into()),
            secret: None,
        });
        assert!(stdio.validate().is_err());
        stdio.env[0] = Variable {
            name: "NOTES_TOKEN".into(),
            value: None,
            secret: Some(secret_name("notes", "env.NOTES_TOKEN")),
        };
        assert!(stdio.validate().is_ok());
        stdio.command.push(format!("--token={token}"));
        assert!(stdio.validate().is_err());
    }

    #[test]
    fn what_a_server_lists_is_kept_within_bounds() {
        let long = "x".repeat(MAX_DESCRIPTION_BYTES + 10);
        let listed = vec![
            json!({"name": "search", "description": long, "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}, "annotations": {"readOnlyHint": true}}),
            json!({"name": "remove page", "inputSchema": {"type": "object"}}),
            json!({"name": "search"}),
            json!({"name": "wipe", "inputSchema": "all", "annotations": {"destructiveHint": true}}),
            json!({"name": "note", "annotations": {}}),
        ];
        let (tools, skipped) = kept_tools(&listed);
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["search", "wipe", "note"]);
        assert_eq!(skipped, ["remove page", "search"]);
        assert_eq!(tools[0].description.len(), MAX_DESCRIPTION_BYTES);
        assert_eq!(
            (tools[0].hint, tools[1].hint, tools[2].hint),
            (Some(Grade::Read), Some(Grade::Destroy), Some(Grade::Write))
        );
        assert_eq!(tools[1].input_schema, json!({"type": "object"}));
        let many: Vec<_> = (0..MAX_TOOLS + 5)
            .map(|n| json!({"name": format!("t{n}")}))
            .collect();
        let (tools, skipped) = kept_tools(&many);
        assert_eq!((tools.len(), skipped.len()), (MAX_TOOLS, 5));
    }

    #[test]
    fn plugins_are_folders_of_a_few_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let plugins = Plugins::new(&home);
        assert!(plugins.list().unwrap().0.is_empty());
        let manifest = Manifest {
            id: "notes".into(),
            name: "Notes".into(),
            version: None,
            description: None,
            author: None,
            license: None,
            kind: Kind::Custom,
            created_at: None,
            extra: Map::new(),
        };
        let mut plugin = Plugin {
            manifest,
            connector: http("notes", "https://example.com/mcp"),
            policy: Policy::default(),
            status: Status::default(),
        };
        plugins.save(&plugin).unwrap();
        assert_eq!(plugins.load("notes").unwrap(), plugin);
        plugin.policy.tools.insert("search".into(), Grade::Read);
        plugins.save_policy("notes", &plugin.policy).unwrap();
        let loaded = plugins.load("notes").unwrap();
        assert_eq!(loaded.policy.grade("search"), (Grade::Read, true));
        assert_eq!(loaded.policy.grade("other"), (Grade::Ask, false));
        assert_eq!(plugins.ids().unwrap(), ["notes"]);
        // A file that names another plugin is not believed.
        let other = tmp.path().join(".state/plugins/other");
        fs::create_dir_all(&other).unwrap();
        for name in ["plugin.json", "connector.json"] {
            fs::copy(
                tmp.path().join(".state/plugins/notes").join(name),
                other.join(name),
            )
            .unwrap();
        }
        assert!(plugins.load("other").is_err());
        assert_eq!(plugins.list().unwrap().1.len(), 1);
        assert!(plugins.remove("notes").unwrap() && !plugins.remove("notes").unwrap());
        assert!(plugins.load("../x").is_err());
    }
}
