//! The daemon as a client of an MCP server: JSON-RPC 2.0 over the standard
//! input and output of a program that it starts, or over streamable HTTP.
//!
//! Only what the broker needs is spoken: `initialize`, the
//! `notifications/initialized` after it, `tools/list` with its pages, and
//! `tools/call`. Every request has a time limit and every answer a size
//! limit, since the server is somebody else's program.
//!
//! A program gets only the environment it is given (see [`BASE_VARIABLES`]),
//! never the daemon's as a whole. A token for an HTTP server is put on each
//! request here and is nowhere else; nothing in this file prints one.

use serde_json::{Value, json};
use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use crate::harness::child::{self, Child, Outbox};

/// The newest protocol this was written against.
pub const PROTOCOL: &str = "2025-06-18";
/// The versions whose `tools` are what this reads.
const KNOWN: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// What a server may say went wrong, at most.
const MAX_ERROR_CHARS: usize = 400;
/// How long a session id of a server may be.
const MAX_SESSION_BYTES: usize = 512;

/// What a program needs to run at all, taken from the daemon's environment
/// if it is there: where programs are, where the person's files are, and how
/// text is written. Nothing else of the daemon's reaches a server.
#[cfg(not(windows))]
pub const BASE_VARIABLES: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TMPDIR",
];
#[cfg(windows)]
pub const BASE_VARIABLES: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "USERPROFILE",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "TEMP",
    "TMP",
];

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How long one request may take.
    pub request: Duration,
    /// How long the server has to start and say what it is.
    pub start: Duration,
    /// How long one answer may be, in bytes.
    pub max_bytes: usize,
    /// How many pages of tools are asked for.
    pub max_pages: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(60),
            start: Duration::from_secs(20),
            max_bytes: 4 * 1024 * 1024,
            max_pages: 20,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpError {
    /// It cannot be started or reached, or it ended.
    Unreachable(String),
    /// No answer in time.
    Timeout,
    /// An answer of more bytes than are taken.
    TooLarge,
    /// The server did not take the sign-in.
    Unauthorized,
    /// The server's own error for a request.
    Rpc { code: i64, message: String },
    /// What it answered is not the protocol.
    Protocol(String),
    /// The server no longer knows the session: begin again.
    SessionGone,
}

impl McpError {
    /// A stable word for programs.
    pub fn code(&self) -> &'static str {
        match self {
            McpError::Unreachable(_) | McpError::SessionGone => "unreachable",
            McpError::Timeout => "timeout",
            McpError::TooLarge => "too_large",
            McpError::Unauthorized => "unauthorized",
            McpError::Rpc { .. } => "server_error",
            McpError::Protocol(_) => "protocol",
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpError::Unreachable(why) => write!(f, "the server cannot be reached: {why}"),
            McpError::Timeout => write!(f, "the server did not answer in time"),
            McpError::TooLarge => write!(f, "the server's answer was longer than is taken"),
            McpError::Unauthorized => {
                write!(f, "the server did not take the sign-in; connect it again")
            }
            McpError::Rpc { code, message } => {
                write!(f, "the server answered with an error ({code}): {message}")
            }
            McpError::Protocol(why) => {
                write!(f, "the server did not answer as an MCP server does: {why}")
            }
            McpError::SessionGone => write!(f, "the server ended the session"),
        }
    }
}

fn short(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_ERROR_CHARS)
        .collect();
    line.trim().to_owned()
}

/// The answer in `message` to the request `id`, if it is one.
fn answer_to(message: &Value, id: u64) -> Option<Result<Value, McpError>> {
    if message.get("method").is_some() || message["id"] != json!(id) {
        return None;
    }
    if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
        let code = error["code"].as_i64().unwrap_or(0);
        let message = short(error["message"].as_str().unwrap_or("no message"));
        return Some(Err(McpError::Rpc { code, message }));
    }
    match message.get("result") {
        Some(result) => Some(Ok(result.clone())),
        None => Some(Err(McpError::Protocol(
            "an answer with neither a result nor an error".into(),
        ))),
    }
}

/// One way to exchange messages with a server.
trait Wire: Send {
    /// Sends a request and waits for the answer with its id.
    fn ask(&mut self, id: u64, message: &Value, wait: Duration) -> Result<Value, McpError>;
    /// Sends what has no answer.
    fn tell(&mut self, message: &Value, wait: Duration) -> Result<(), McpError>;
    /// The protocol version that both speak from now on.
    fn agreed(&mut self, _version: &str) {}
    /// Forgets the session, to begin again.
    fn reset(&mut self) {}
    fn close(&mut self) {}
}

// A program

enum Incoming {
    Message(Value),
    Exit(Option<i32>, String),
}

struct Program {
    child: Child,
    outbox: Outbox,
    inbox: Receiver<Incoming>,
}

impl Program {
    fn start(
        argv: &[String],
        env: &[(String, String)],
        alive: Arc<AtomicBool>,
        limits: Limits,
    ) -> Result<Self, McpError> {
        let failed = |e: std::io::Error| {
            McpError::Unreachable(format!(
                "{} cannot be started: {e}",
                argv.first().map_or("the program", String::as_str)
            ))
        };
        let mut command = child::command(argv, None).map_err(failed)?;
        // Only what it is given: the daemon's own environment has what the
        // person's shell had, and that is no server's to read.
        command.env_clear();
        for name in BASE_VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                // Not if a secret of the vault is in it.
                let text = value.to_string_lossy();
                if crate::vault::hide(&text) == text {
                    command.env(name, value);
                }
            }
        }
        for (name, value) in env {
            command.env(name, value);
        }
        // Nowhere that is a project's or a bot's.
        command.current_dir(std::env::temp_dir());
        let (outbox, lines) = child::outbox();
        let (sender, inbox) = channel();
        let ended = sender.clone();
        let on_message = move |message: Value| drop(sender.send(Incoming::Message(message)));
        let on_exit = move |code: Option<i32>, said: String| {
            alive.store(false, Ordering::Relaxed);
            let _ = ended.send(Incoming::Exit(code, said));
        };
        let child = Child::spawn_bounded(command, lines, limits.max_bytes, on_message, on_exit)
            .map_err(failed)?;
        Ok(Self {
            child,
            outbox,
            inbox,
        })
    }
}

impl Wire for Program {
    fn ask(&mut self, id: u64, message: &Value, wait: Duration) -> Result<Value, McpError> {
        self.outbox.send(message);
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = match self.inbox.recv_timeout(left) {
                Ok(Incoming::Message(message)) => message,
                Ok(Incoming::Exit(code, said)) => {
                    let code =
                        code.map_or("by a signal".to_owned(), |code| format!("with code {code}"));
                    let said = if said.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", short(&said))
                    };
                    return Err(McpError::Unreachable(format!(
                        "its program ended {code}{said}"
                    )));
                }
                Err(RecvTimeoutError::Timeout) => {
                    // So that it does not go on with what nobody waits for.
                    self.outbox.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id, "reason": "timed out" } }));
                    return Err(McpError::Timeout);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(McpError::Unreachable("its program ended".into()));
                }
            };
            if child::is_too_long(&message) {
                return Err(McpError::TooLarge);
            }
            if let Some(answer) = answer_to(&message, id) {
                return answer;
            }
            // What the server asks of its client: nothing of that is offered.
            if let (Some(method), Some(asked)) = (
                message["method"].as_str(),
                message.get("id").filter(|id| !id.is_null()),
            ) {
                let reply = match method {
                    "ping" => json!({ "jsonrpc": "2.0", "id": asked, "result": {} }),
                    _ => {
                        json!({ "jsonrpc": "2.0", "id": asked, "error": { "code": -32601, "message": "not supported by this client" } })
                    }
                };
                self.outbox.send(&reply);
            }
            // Notifications, and answers to what is no longer waited for.
        }
    }

    fn tell(&mut self, message: &Value, _wait: Duration) -> Result<(), McpError> {
        self.outbox.send(message);
        Ok(())
    }

    fn close(&mut self) {
        // The end of its input is how a stdio server is asked to end.
        self.outbox.close();
        if !self.child.wait(Duration::from_millis(300)) {
            self.child.stop(Duration::from_millis(700));
        }
    }
}

// Streamable HTTP

struct Http {
    client: reqwest::blocking::Client,
    url: String,
    headers: Vec<(String, String)>,
    /// Goes with each request, and is kept nowhere else.
    token: Option<String>,
    session: Option<String>,
    version: Option<String>,
    max_bytes: usize,
}

impl Http {
    fn start(
        url: &str,
        headers: &[(String, String)],
        token: Option<String>,
        limits: Limits,
    ) -> Result<Self, McpError> {
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| McpError::Unreachable("its URL cannot be read".into()))?;
        // A token is never sent on to wherever a server points.
        let mut builder = reqwest::blocking::Client::builder()
            .connect_timeout(limits.start)
            .redirect(reqwest::redirect::Policy::none());
        if super::is_loopback(&parsed) {
            // What is on this machine is not asked for through a proxy.
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| McpError::Unreachable(short(&e.without_url().to_string())))?;
        Ok(Self {
            client,
            url: url.to_owned(),
            headers: headers.to_vec(),
            token,
            session: None,
            version: None,
            max_bytes: limits.max_bytes,
        })
    }

    fn send(
        &mut self,
        message: &Value,
        wait: Duration,
    ) -> Result<Option<reqwest::blocking::Response>, McpError> {
        let mut request = self
            .client
            .post(&self.url)
            .timeout(wait)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(version) = &self.version {
            request = request.header("MCP-Protocol-Version", version.as_str());
        }
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session.as_str());
        }
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response =
            request
                .body(message.to_string())
                .send()
                .map_err(|e| match e.is_timeout() {
                    true => McpError::Timeout,
                    false => McpError::Unreachable(short(&e.without_url().to_string())),
                })?;
        let status = response.status().as_u16();
        match status {
            401 | 403 => return Err(McpError::Unauthorized),
            404 if self.session.is_some() => return Err(McpError::SessionGone),
            202 | 204 => return Ok(None),
            200..=299 => {}
            300..=399 => {
                return Err(McpError::Unreachable(format!(
                    "it answered {status}, which sends the request elsewhere; give the URL it is really at"
                )));
            }
            _ => return Err(McpError::Unreachable(format!("it answered {status}"))),
        }
        let given = response
            .headers()
            .get("mcp-session-id")
            .and_then(|id| id.to_str().ok());
        if let Some(id) = given.filter(|id| {
            !id.is_empty()
                && id.len() <= MAX_SESSION_BYTES
                && id.chars().all(|c| c.is_ascii_graphic())
        }) {
            self.session = Some(id.to_owned());
        }
        Ok(Some(response))
    }
}

fn read_failed(error: std::io::Error) -> McpError {
    let said = error.to_string();
    if error.kind() == std::io::ErrorKind::TimedOut || said.contains("timed out") {
        return McpError::Timeout;
    }
    McpError::Unreachable(short(&said))
}

/// The answer to `id` among the events of a stream.
fn read_events(body: impl Read, id: u64, most: usize) -> Result<Value, McpError> {
    let mut reader = BufReader::new(body.take(most as u64 + 1));
    let (mut line, mut data, mut read) = (Vec::new(), String::new(), 0usize);
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).map_err(read_failed)?;
        read += n;
        if read > most {
            return Err(McpError::TooLarge);
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\n', '\r']);
        if n > 0 && !text.is_empty() {
            if let Some(value) = text.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
            }
            // Comments, names of events and ids of events are not needed.
            continue;
        }
        // An empty line, or the end: one event is whole.
        if !data.is_empty() {
            let message: Option<Value> = serde_json::from_str(&data).ok();
            data.clear();
            let messages = match message {
                Some(Value::Array(messages)) => messages,
                Some(message) => vec![message],
                None => Vec::new(),
            };
            if let Some(answer) = messages.iter().find_map(|message| answer_to(message, id)) {
                return answer;
            }
        }
        if n == 0 {
            return Err(McpError::Protocol(
                "its stream ended without an answer".into(),
            ));
        }
    }
}

impl Wire for Http {
    fn ask(&mut self, id: u64, message: &Value, wait: Duration) -> Result<Value, McpError> {
        let most = self.max_bytes;
        let Some(response) = self.send(message, wait)? else {
            return Err(McpError::Protocol(
                "it took a request as if it needed no answer".into(),
            ));
        };
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|kind| kind.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if kind.starts_with("text/event-stream") {
            return read_events(response, id, most);
        }
        let mut body = Vec::new();
        response
            .take(most as u64 + 1)
            .read_to_end(&mut body)
            .map_err(read_failed)?;
        if body.len() > most {
            return Err(McpError::TooLarge);
        }
        let parsed: Value = serde_json::from_slice(&body)
            .map_err(|_| McpError::Protocol("its answer is not JSON".into()))?;
        let messages = match parsed {
            Value::Array(messages) => messages,
            message => vec![message],
        };
        let answer = messages.iter().find_map(|message| answer_to(message, id));
        answer.unwrap_or_else(|| {
            Err(McpError::Protocol(
                "its answer is to another request".into(),
            ))
        })
    }

    fn tell(&mut self, message: &Value, wait: Duration) -> Result<(), McpError> {
        self.send(message, wait).map(drop)
    }

    fn agreed(&mut self, version: &str) {
        self.version = Some(version.to_owned());
    }

    fn reset(&mut self) {
        self.session = None;
        self.version = None;
    }

    fn close(&mut self) {
        // Says that the session is over, to a server that keeps one.
        let Some(session) = self.session.take() else {
            return;
        };
        let mut request = self
            .client
            .delete(&self.url)
            .timeout(Duration::from_secs(3))
            .header("Mcp-Session-Id", session);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let _ = request.send();
    }
}

/// A connection to one server, after the handshake.
pub struct Client {
    wire: Mutex<Box<dyn Wire>>,
    next: AtomicU64,
    limits: Limits,
    /// What the server calls itself.
    server: Mutex<String>,
    alive: Arc<AtomicBool>,
    used: Mutex<Instant>,
}

impl Client {
    /// Starts `argv` with `env` (and [`BASE_VARIABLES`]) and shakes hands.
    pub fn stdio(
        argv: &[String],
        env: &[(String, String)],
        limits: Limits,
    ) -> Result<Self, McpError> {
        let alive = Arc::new(AtomicBool::new(true));
        let wire = Program::start(argv, env, alive.clone(), limits)?;
        Self::begin(Box::new(wire), alive, limits)
    }

    /// Shakes hands with the server at `url`. `token` goes with each request
    /// as `Authorization: Bearer`.
    pub fn http(
        url: &str,
        headers: &[(String, String)],
        token: Option<String>,
        limits: Limits,
    ) -> Result<Self, McpError> {
        let wire = Http::start(url, headers, token, limits)?;
        Self::begin(Box::new(wire), Arc::new(AtomicBool::new(true)), limits)
    }

    fn begin(
        wire: Box<dyn Wire>,
        alive: Arc<AtomicBool>,
        limits: Limits,
    ) -> Result<Self, McpError> {
        let client = Self {
            wire: Mutex::new(wire),
            next: AtomicU64::new(1),
            limits,
            server: Mutex::default(),
            alive,
            used: Mutex::new(Instant::now()),
        };
        let shaken = {
            let mut wire = client.wire.lock().unwrap();
            client.shake(wire.as_mut())
        };
        match shaken {
            Ok(()) => Ok(client),
            Err(e) => {
                client.close();
                Err(e)
            }
        }
    }

    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn shake(&self, wire: &mut dyn Wire) -> Result<(), McpError> {
        let id = self.id();
        let hello = json!({
            "jsonrpc": "2.0", "id": id, "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": { "name": "nightherd", "title": "Nightherd", "version": crate::VERSION },
            },
        });
        let said = wire.ask(id, &hello, self.limits.start)?;
        let Some(version) = said["protocolVersion"]
            .as_str()
            .filter(|version| KNOWN.contains(version))
        else {
            let theirs = short(&said["protocolVersion"].to_string());
            return Err(McpError::Protocol(format!(
                "it speaks version {theirs} of the protocol, which this does not know"
            )));
        };
        wire.agreed(version);
        let name = short(said["serverInfo"]["name"].as_str().unwrap_or_default());
        let release = short(said["serverInfo"]["version"].as_str().unwrap_or_default());
        *self.server.lock().unwrap() = format!("{name} {release}")
            .trim()
            .chars()
            .take(120)
            .collect();
        wire.tell(
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            self.limits.start,
        )
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        *self.used.lock().unwrap() = Instant::now();
        let mut wire = self.wire.lock().unwrap();
        let mut again = true;
        loop {
            let id = self.id();
            let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            match wire.ask(id, &message, self.limits.request) {
                // The server refused the request for want of a session, so it did nothing: once more, in a new one.
                Err(McpError::SessionGone) if again => {
                    again = false;
                    wire.reset();
                    self.shake(wire.as_mut())?;
                }
                Err(e) => {
                    if matches!(e, McpError::Unreachable(_) | McpError::SessionGone) {
                        self.alive.store(false, Ordering::Relaxed);
                    }
                    *self.used.lock().unwrap() = Instant::now();
                    return Err(e);
                }
                Ok(result) => {
                    *self.used.lock().unwrap() = Instant::now();
                    return Ok(result);
                }
            }
        }
    }

    /// Every tool the server has, as it lists them.
    pub fn tools(&self) -> Result<Vec<Value>, McpError> {
        let (mut tools, mut cursor): (Vec<Value>, Option<String>) = (Vec::new(), None);
        for _ in 0..self.limits.max_pages.max(1) {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let page = self.request("tools/list", params)?;
            let Some(listed) = page["tools"].as_array() else {
                return Err(McpError::Protocol("its list of tools is no list".into()));
            };
            tools.extend(listed.iter().cloned());
            cursor = page["nextCursor"]
                .as_str()
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    /// Calls one tool. The answer is the server's, as it is: see `result`.
    pub fn call(&self, name: &str, arguments: &Value) -> Result<Value, McpError> {
        let result = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "the answer of a tool is no object".into(),
            ));
        }
        Ok(result)
    }

    pub fn server(&self) -> String {
        self.server.lock().unwrap().clone()
    }

    /// Whether it can still be asked: a program that ended cannot.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// For how long nothing was asked of it.
    pub fn idle(&self) -> Duration {
        self.used.lock().unwrap().elapsed()
    }

    /// Ends the session, and the program with all it started.
    pub fn close(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.wire.lock().unwrap().close();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Ok(wire) = self.wire.get_mut() {
            wire.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_told_from_everything_else() {
        assert_eq!(
            answer_to(
                &json!({"jsonrpc": "2.0", "id": 3, "result": {"ok": true}}),
                3
            ),
            Some(Ok(json!({"ok": true})))
        );
        assert_eq!(
            answer_to(&json!({"jsonrpc": "2.0", "id": 4, "result": {}}), 3),
            None
        );
        // A request of the server's own with the same number is no answer.
        assert_eq!(
            answer_to(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}), 3),
            None
        );
        let failed = answer_to(
            &json!({"id": 3, "error": {"code": -32602, "message": "no\nsuch tool"}}),
            3,
        );
        assert_eq!(
            failed,
            Some(Err(McpError::Rpc {
                code: -32602,
                message: "no such tool".into()
            }))
        );
        assert!(matches!(
            answer_to(&json!({"id": 3}), 3),
            Some(Err(McpError::Protocol(_)))
        ));
    }

    #[test]
    fn a_stream_of_events_is_read_up_to_the_answer() {
        let stream = ": hello\r\n\r\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
                      id: 7\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":5,\"result\":{\"n\":1}}\n\nnever read";
        assert_eq!(read_events(stream.as_bytes(), 5, 4096), Ok(json!({"n": 1})));
        // Without an empty line after it, the last event still counts.
        assert_eq!(
            read_events("data: {\"id\":5,\"result\":2}".as_bytes(), 5, 4096),
            Ok(json!(2))
        );
        assert!(matches!(
            read_events("data: {\"id\":6,\"result\":2}\n\n".as_bytes(), 5, 4096),
            Err(McpError::Protocol(_))
        ));
        let long = format!("data: {{\"id\":5,\"result\":\"{}\"}}\n\n", "x".repeat(5000));
        assert_eq!(
            read_events(long.as_bytes(), 5, 4096),
            Err(McpError::TooLarge)
        );
    }
}
