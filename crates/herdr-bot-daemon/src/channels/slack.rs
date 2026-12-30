//! Slack, by Socket Mode: the daemon opens a WebSocket to Slack and gets the
//! events there, so it needs no address others can reach.
//!
//! Two tokens: the app's (`xapp-`, scope `connections:write`) opens the
//! connection, the bot's (`xoxb-`, `chat:write`) posts. Slack sends an event
//! again until it is acknowledged, and closes the connection every hour or so.
//!
//! What was written while the daemon was off is read afterwards with
//! `conversations.history` and `conversations.replies` (scopes
//! `channels:history` and the like). Files come from Slack's own hosts with
//! the bot's token (`files:read`) and go out by its upload addresses
//! (`files:write`). A card goes out as Block Kit blocks.

use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{LazyLock, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message as Frame, WebSocket};

use super::secrets::Secrets;
use super::{
    Adapter, Capabilities, ChannelError, Incoming, IncomingAttachment, MessageKind, OutgoingAttachment, OutgoingMessage, Place, Sink, Token, card_lines,
    card_text,
};

pub const TOKENS: [Token; 2] = [
    Token { name: "app", variable: "HERDR_SLACK_APP_TOKEN", prefix: "xapp-" },
    Token { name: "bot", variable: "HERDR_SLACK_BOT_TOKEN", prefix: "xoxb-" },
];

const API: &str = "https://slack.com/api";
/// For tests against a stand-in on this machine. Never another host: it gets the tokens.
const API_VARIABLE: &str = "HERDR_SLACK_API";

/// Slack suggests 4,000 characters; some take more once they are escaped.
const MAX_CHARS: usize = 3_000;
const MAX_PARTS: usize = 6;
const PATIENCE: Duration = Duration::from_secs(20);
/// Slack pings more often than this. Without a word for so long, ask; then give up.
const QUIET: Duration = Duration::from_secs(40);
const DEAD: Duration = Duration::from_secs(80);
/// A file, in or out, is at most this large.
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// A file takes longer than a call.
const FILE_PATIENCE: Duration = Duration::from_secs(120);
/// Messages asked of Slack at once when catching up; it advises no more.
const MAX_BACKFILL: usize = 200;
/// Threads that began since, looked into in one catch-up of a channel.
const MAX_THREADS: usize = 20;
/// Pages read of one list in one catch-up, so that it ends. Only the oldest
/// that are asked for are kept while reading, however many pages there are.
/// A channel with more than that many pages since the cursor is not caught
/// up: Slack gives the newest first, so what was read is not what comes next.
const MAX_PAGES: usize = 500;
/// Messages from before the cursor that are looked at again, for whether
/// they were edited since.
const MAX_RECHECKED: usize = 50;
/// Threads that are remembered as not caught up to their end, for each channel.
const MAX_CARRIED: usize = 100;
/// Slack takes 3,000 characters in the text of a block, and 150 in a header.
const MAX_BLOCK_CHARS: usize = 2_900;
const MAX_HEADER_CHARS: usize = 150;

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// What the adapter can do, also while nothing is connected.
pub const CAPABILITIES: Capabilities = Capabilities { threads: true, attachments: true, reactions: true, edits: true, backfill: true, cards: true };

pub struct Slack {
    api: String,
    http: reqwest::blocking::Client,
    secrets: Secrets,
    /// By channel: threads that have replies after where the last catch-up
    /// of the channel stopped. The next one asks for them too, since their
    /// first messages are behind its cursor by then (see `backfill`).
    carried: Mutex<HashMap<String, Vec<String>>>,
}

pub fn api() -> io::Result<String> {
    let Some(given) = std::env::var(API_VARIABLE).ok().filter(|url| !url.is_empty()) else {
        return Ok(API.into());
    };
    let host = given.strip_prefix("http://").and_then(|rest| rest.split('/').next()).and_then(|host| host.rsplit_once(':'));
    match host {
        Some(("127.0.0.1" | "localhost", port)) if port.parse::<u16>().is_ok() => Ok(given.trim_end_matches('/').into()),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{API_VARIABLE} is for tests: only http://127.0.0.1:<port>"))),
    }
}

impl Slack {
    pub fn new(secrets: Secrets, api: String) -> io::Result<Self> {
        let mut http = reqwest::blocking::Client::builder()
            .timeout(PATIENCE)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("nightherd-botd/", env!("CARGO_PKG_VERSION")));
        if api != API {
            http = http.no_proxy();
        }
        let http = http.build().map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self { api, http, secrets, carried: Mutex::default() })
    }

    /// One call of Slack's Web API.
    fn call(&self, method: &str, token: &str, body: &Value) -> Result<Value, ChannelError> {
        let request = self.http.post(format!("{}/{method}", self.api)).bearer_auth(self.secrets.get(token));
        let request = request.header("Content-Type", "application/json; charset=utf-8").body(body.to_string());
        self.finish(method, request)
    }

    /// One of the methods that read, which take their arguments as a form and not as JSON.
    fn read(&self, method: &str, arguments: &[(&str, String)]) -> Result<Value, ChannelError> {
        let request = self.http.post(format!("{}/{method}", self.api)).bearer_auth(self.secrets.get("bot")).form(arguments);
        // Nothing is lost by asking again.
        self.finish(method, request).map_err(|e| match e {
            ChannelError::Unsure(error) => ChannelError::Later(error, None),
            other => other,
        })
    }

    fn finish(&self, method: &str, request: reqwest::blocking::RequestBuilder) -> Result<Value, ChannelError> {
        let say = |error: &dyn std::fmt::Display| self.secrets.hide(&format!("Slack ({method}): {error}"));
        let answer = request.send().map_err(|e| match e.is_connect() {
            true => ChannelError::Later(say(&"no connection"), None),
            // It may have gone through.
            false => ChannelError::Unsure(say(&if e.is_timeout() { "no answer in time" } else { "the connection broke" })),
        })?;
        let status = answer.status();
        let wait = answer.headers().get("Retry-After").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        if status.as_u16() == 429 {
            return Err(ChannelError::Later(say(&"too many messages"), Some(wait.unwrap_or(30).min(3600) * 1000)));
        }
        if !status.is_success() {
            return Err(ChannelError::Unsure(say(&status)));
        }
        let answer = answer.text().map_err(|_| ChannelError::Unsure(say(&"the connection broke")))?;
        let answer: Value = serde_json::from_str(&answer).map_err(|_| ChannelError::Unsure(say(&"an answer that is not JSON")))?;
        if answer["ok"] == true {
            return Ok(answer);
        }
        let error = answer["error"].as_str().unwrap_or("unknown error");
        Err(match error {
            "ratelimited" | "rate_limited" => ChannelError::Later(say(&"too many messages"), Some(wait.unwrap_or(30) * 1000)),
            "fatal_error" | "internal_error" | "request_timeout" | "service_unavailable" => ChannelError::Unsure(say(&error)),
            _ => ChannelError::Refused(say(&match error {
                "not_in_channel" | "channel_not_found" | "no_permission" => format!("{error}. Invite the app to the channel"),
                "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive" | "not_allowed_token_type" => {
                    format!("{error}. Run channel connect again with new tokens")
                }
                "missing_scope" => format!("{error}. Give the app the scope {}", answer["needed"].as_str().unwrap_or("it needs")),
                _ => error.to_owned(),
            })),
        })
    }

    /// Nothing is lost by asking for these again.
    fn ask(&self, method: &str, token: &str) -> Result<Value, ChannelError> {
        self.call(method, token, &json!({})).map_err(|e| match e {
            ChannelError::Unsure(error) => ChannelError::Later(error, None),
            other => other,
        })
    }

    fn connect(&self, url: &str) -> Result<(Socket, TcpStream), ChannelError> {
        // The address has a ticket in it, so no error quotes it.
        let later = |what: &str| ChannelError::Later(format!("Slack: {what}"), None);
        let odd = || later("an address that is not Slack's");
        let parsed = reqwest::Url::parse(url).map_err(|_| odd())?;
        let host = parsed.host_str().unwrap_or_default();
        let real = parsed.scheme() == "wss" && (host == "slack.com" || host.ends_with(".slack.com"));
        let local = self.api != API && parsed.scheme() == "ws" && ["127.0.0.1", "localhost"].contains(&host);
        if !real && !local {
            return Err(odd());
        }
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addresses = (host, port).to_socket_addrs().map_err(|_| later("cannot find its address"))?;
        let stream = addresses.into_iter().find_map(|address| TcpStream::connect_timeout(&address, PATIENCE).ok());
        let stream = stream.ok_or_else(|| later("no connection"))?;
        let limits = stream.set_read_timeout(Some(PATIENCE)).and_then(|()| stream.set_write_timeout(Some(PATIENCE)));
        let handle = limits.and_then(|()| stream.try_clone()).map_err(|_| later("no connection"))?;
        let (socket, _) = tungstenite::client_tls(url, stream).map_err(|_| later("the connection was refused"))?;
        Ok((socket, handle))
    }

    /// Whether an address is one the bot's token or a file may go to: Slack's
    /// own hosts by `https`, and with a stand-in only this machine.
    fn ours(&self, url: &str) -> Option<reqwest::Url> {
        let parsed = reqwest::Url::parse(url).ok()?;
        let host = parsed.host_str().unwrap_or_default();
        let plain = parsed.username().is_empty() && parsed.password().is_none();
        let fits = match self.api == API {
            true => parsed.scheme() == "https" && (host == "slack.com" || host.ends_with(".slack.com")),
            false => parsed.scheme() == "http" && ["127.0.0.1", "localhost"].contains(&host),
        };
        (plain && fits).then_some(parsed)
    }

    /// Messages of `conversations.history` or `conversations.replies` after
    /// `since`, as they would have come in, oldest first: the oldest `keep`
    /// of them, each with how many replies it has. All pages are read, since
    /// Slack gives the newest of a channel first. Also whether that is all
    /// there is: of a thread, which Slack gives oldest first, reading stops
    /// once there are enough. A channel that has more pages than are read
    /// (`MAX_PAGES`) gives nothing and fails: the oldest were not reached,
    /// and whoever read on from the newer ones would pass them over.
    fn missed(&self, method: &str, arguments: &[(&str, String)], channel: &str, me: &str, since: Option<u64>, keep: usize) -> Result<(Vec<(Incoming, u64)>, bool), ChannelError> {
        let oldest_first = method == "conversations.replies";
        let (mut found, mut whole, mut next): (Vec<(Incoming, u64)>, bool, Option<String>) = (Vec::new(), true, None);
        for _ in 0..MAX_PAGES {
            let mut arguments = arguments.to_vec();
            arguments.extend(next.take().map(|cursor| ("cursor", cursor)));
            let answer = self.read(method, &arguments)?;
            let read = |message: &Value| {
                let mut event = message.clone();
                event["channel"] = json!(channel);
                let replies = message["reply_count"].as_u64().unwrap_or(0);
                incoming(&json!({ "event": event }), me).map(|message| (message, replies))
            };
            found.extend(answer["messages"].as_array().into_iter().flatten().filter_map(read));
            // Slack leaves out what is at `oldest` itself, but a thread always begins with its first message.
            found.retain(|(message, _)| match (since, at(message)) {
                (Some(since), Some(at)) => at > since,
                _ => true,
            });
            found.sort_by_key(|(message, _)| at(message));
            found.dedup_by(|a, b| a.0.id == b.0.id);
            if found.len() > keep {
                found.truncate(keep);
                whole = false;
            }
            next = answer["response_metadata"]["next_cursor"].as_str().filter(|cursor| !cursor.is_empty()).map(str::to_owned);
            if answer["has_more"] != true || next.is_none() {
                return Ok((found, whole));
            }
            if oldest_first && found.len() >= keep {
                break;
            }
        }
        match oldest_first {
            true => Ok((found, false)),
            false => Err(ChannelError::Refused(self.secrets.hide(&format!("Slack ({method}): more than {MAX_PAGES} pages were written in {channel} since it was last read, too many to catch up with")))),
        }
    }

    /// Messages of a channel from before `since` that were edited after it, as the edits they are.
    fn edited(&self, channel: &str, since_cursor: &str, me: &str) -> Result<Vec<Incoming>, ChannelError> {
        let Some(since) = ts_ms_exact(since_cursor) else { return Ok(Vec::new()) };
        let arguments = [("channel", channel.to_owned()), ("limit", MAX_RECHECKED.to_string()), ("latest", since_cursor.to_owned()), ("inclusive", "true".to_owned())];
        let answer = self.read("conversations.history", &arguments)?;
        let edit = |message: &Value| {
            let (ts, when) = (message["ts"].as_str()?, message["edited"]["ts"].as_str()?);
            if ts_ms_exact(ts)? > since || ts_ms_exact(when)? <= since {
                return None;
            }
            let event = json!({ "type": "message", "subtype": "message_changed", "channel": channel, "event_ts": when, "message": message });
            incoming(&json!({ "event": event }), me)
        };
        Ok(answer["messages"].as_array().into_iter().flatten().filter_map(edit).collect())
    }

    /// One file, by Slack's three steps: ask where to put it, put it there, say where it belongs.
    fn upload(&self, to: &Place, file: &OutgoingAttachment) -> Result<(), ChannelError> {
        if file.bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(ChannelError::Refused(format!("Slack: {} is too large to send (20 MB at most)", file_name(&file.name))));
        }
        let name = file_name(&file.name);
        let asked = self.read("files.getUploadURLExternal", &[("filename", name.clone()), ("length", file.bytes.len().to_string())])?;
        let refused = |what: &str| ChannelError::Refused(format!("Slack (files.getUploadURLExternal): {what}"));
        let url = asked["upload_url"].as_str().and_then(|url| self.ours(url)).ok_or_else(|| refused("an address that is not Slack's"))?;
        let id = asked["file_id"].as_str().ok_or_else(|| refused("no file id"))?;
        let kind = file.mime_type.as_deref().filter(|kind| kind.parse::<reqwest::header::HeaderValue>().is_ok()).unwrap_or("application/octet-stream");
        // The address is the ticket, so no token goes with it and no error quotes it.
        let put = self.http.post(url).timeout(FILE_PATIENCE).header("Content-Type", kind).body(file.bytes.clone()).send();
        match put {
            Ok(answer) if answer.status().is_success() => {}
            Ok(answer) => return Err(ChannelError::Later(format!("Slack (file upload): {}", answer.status()), None)),
            Err(_) => return Err(ChannelError::Later("Slack (file upload): the connection broke".into(), None)),
        }
        let mut done = json!({ "files": [{ "id": id, "title": name }], "channel_id": to.channel });
        if let Some(thread) = &to.thread {
            done["thread_ts"] = json!(thread);
        }
        self.call("files.completeUploadExternal", "bot", &done).map(drop)
    }

    fn post(&self, to: &Place, text: &str, blocks: Option<Value>) -> Result<String, ChannelError> {
        let mut body = json!({
            "channel": to.channel,
            "text": text,
            // A preview would make Slack fetch an address that the bot wrote.
            "unfurl_links": false,
            "unfurl_media": false,
        });
        if let Some(thread) = &to.thread {
            body["thread_ts"] = json!(thread);
        }
        if let Some(blocks) = blocks {
            body["blocks"] = blocks;
        }
        let answer = self.call("chat.postMessage", "bot", &body)?;
        Ok(answer["ts"].as_str().unwrap_or_default().to_owned())
    }
}

impl Adapter for Slack {
    fn listen(&self, stop: &AtomicBool, sink: &dyn Sink) -> Result<(), ChannelError> {
        let me = self.ask("auth.test", "bot")?["user_id"].as_str().unwrap_or_default().to_owned();
        let opened = self.ask("apps.connections.open", "app")?;
        let (mut socket, stream) = self.connect(opened["url"].as_str().unwrap_or_default())?;
        // Short from here on, to notice `stop`.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let broke = || ChannelError::Later("Slack: the connection broke".into(), None);
        let (mut heard, mut asked) = (Instant::now(), false);
        while !stop.load(Ordering::Relaxed) {
            let frame = match socket.read() {
                Ok(frame) => frame,
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if heard.elapsed() >= DEAD {
                        return Err(broke());
                    }
                    if heard.elapsed() >= QUIET && !asked {
                        asked = true;
                        socket.send(Frame::Ping(Default::default())).map_err(|_| broke())?;
                    }
                    continue;
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return Ok(()),
                Err(_) => return Err(broke()),
            };
            (heard, asked) = (Instant::now(), false);
            let text = match frame {
                Frame::Text(text) => text,
                // Reading queued the answer to a ping.
                Frame::Ping(_) => {
                    socket.flush().map_err(|_| broke())?;
                    continue;
                }
                _ => continue,
            };
            let Ok(envelope) = serde_json::from_str::<Value>(&text) else { continue };
            match envelope["type"].as_str() {
                Some("hello") => sink.up(),
                Some("disconnect") if envelope["reason"] == "link_disabled" => {
                    return Err(ChannelError::Refused("Slack: Socket Mode is turned off in the app's settings".into()));
                }
                // It is about to close this connection. What it did not get to say comes on the next one.
                Some("disconnect") => return Ok(()),
                kind => {
                    let message = (kind == Some("events_api")).then(|| incoming(&envelope["payload"], &me)).flatten();
                    if let Some(Err(e)) = message.map(|message| sink.take(message)) {
                        // Not acknowledged, so it comes again.
                        eprintln!("nightherd-botd: cannot take a message from Slack now: {e}");
                        continue;
                    }
                    if let Some(id) = envelope["envelope_id"].as_str() {
                        let ack = json!({ "envelope_id": id }).to_string();
                        socket.send(Frame::text(ack)).map_err(|_| broke())?;
                    }
                }
            }
        }
        let _ = socket.close(None);
        let _ = socket.flush();
        Ok(())
    }

    fn split(&self, text: &str) -> Vec<String> {
        split(text)
    }

    fn send(&self, to: &Place, text: &str) -> Result<(), ChannelError> {
        self.post(to, &mrkdwn(text), None).map(drop)
    }

    /// What was written after `since_cursor` (a `ts`) while nobody listened,
    /// oldest first. Of a thread, its replies; of a channel, its messages and
    /// the replies in the threads that began since. A thread that began
    /// earlier is asked for by itself.
    ///
    /// When there is more than `limit`, or more than `MAX_THREADS` threads,
    /// the oldest are given, and nothing that is later than something left
    /// out: whoever reads on from the last one misses nothing. A thread that
    /// goes on after that last one is remembered and asked for again with the
    /// channel next time, when its first message is no longer among what
    /// Slack lists.
    ///
    /// Of a channel, also the edits made since to its last messages from
    /// before `since_cursor`.
    fn backfill(&self, place: &Place, since_cursor: Option<&str>, limit: usize) -> Result<Vec<Incoming>, ChannelError> {
        let me = self.ask("auth.test", "bot")?["user_id"].as_str().unwrap_or_default().to_owned();
        let limit = limit.clamp(1, MAX_BACKFILL);
        let since = since_cursor.and_then(ts_ms_exact);
        let arguments = |thread: Option<&str>| {
            let mut arguments = vec![("channel", place.channel.clone()), ("limit", MAX_BACKFILL.to_string())];
            arguments.extend(thread.map(|ts| ("ts", ts.to_owned())));
            arguments.extend(since_cursor.map(|since| ("oldest", since.to_owned())));
            arguments
        };
        let plain = |found: Vec<(Incoming, u64)>| found.into_iter().map(|(message, _)| message).collect::<Vec<_>>();
        if let Some(thread) = &place.thread {
            return Ok(plain(self.missed("conversations.replies", &arguments(Some(thread)), &place.channel, &me, since, limit)?.0));
        }
        let (mut found, whole) = self.missed("conversations.history", &arguments(None), &place.channel, &me, since, limit)?;
        // Nothing later than `until` is given: what comes after it was not all read.
        let mut until = match (whole, found.last().and_then(|(message, _)| at(message))) {
            (false, Some(last)) => last,
            _ => u64::MAX,
        };
        let carried = self.carried.lock().unwrap().get(&place.channel).cloned().unwrap_or_default();
        let began: Vec<String> = found.iter().filter(|(_, replies)| *replies > 0).filter_map(|(message, _)| message.external_id.clone()).collect();
        if let Some(first_left) = began.get(MAX_THREADS).and_then(|ts| ts_ms_exact(ts)) {
            until = first_left.saturating_sub(1);
        }
        let from_before = carried.len();
        let threads: Vec<String> = carried.into_iter().chain(began.into_iter().take(MAX_THREADS)).collect();
        let mut ends = Vec::new();
        for (i, thread) in threads.iter().enumerate() {
            let (replies, whole) = match self.missed("conversations.replies", &arguments(Some(thread)), &place.channel, &me, since, limit) {
                // A thread from before that is gone by now is not asked for again.
                Err(ChannelError::Refused(_)) if i < from_before => continue,
                replies => replies?,
            };
            let last = replies.last().and_then(|(message, _)| at(message));
            if let (false, Some(last)) = (whole, last) {
                until = until.min(last);
            }
            ends.push((thread, last, whole));
            found.extend(replies);
        }
        found.sort_by_key(|(message, _)| at(message));
        found.dedup_by(|a, b| a.0.id == b.0.id);
        found.retain(|(message, _)| at(message).is_none_or(|at| at <= until));
        if found.len() > limit {
            found.truncate(limit);
            until = until.min(found.last().and_then(|(message, _)| at(message)).unwrap_or(until));
        }
        // Threads that go on after the last message given. One whose first
        // message is not given either comes again with it.
        let begins_by_then = |thread: &str| ts_ms_exact(thread).is_none_or(|began| began <= until);
        let goes_on = ends.into_iter().filter(|(thread, last, whole)| begins_by_then(thread) && (!whole || last.is_some_and(|last| last > until)));
        let goes_on: Vec<String> = goes_on.map(|(thread, _, _)| thread.clone()).take(MAX_CARRIED).collect();
        let mut found = plain(found);
        if let Some(since_cursor) = since_cursor {
            found.extend(self.edited(&place.channel, since_cursor, &me)?);
            found.sort_by_key(|message| message.at_ms);
        }
        // Only now, when nothing failed: what is given is read on from.
        let mut carried = self.carried.lock().unwrap();
        match goes_on.is_empty() {
            true => carried.remove(&place.channel),
            false => carried.insert(place.channel.clone(), goes_on),
        };
        Ok(found)
    }

    /// A file of a message, by its address. The bot's token goes only to Slack.
    fn fetch_file(&self, file_ref: &str) -> Result<(Vec<u8>, String, Option<String>), ChannelError> {
        let refused = |what: &str| ChannelError::Refused(format!("Slack (file): {what}"));
        let url = self.ours(file_ref).ok_or_else(|| refused("its address is not Slack's, so the token is not sent there"))?;
        let name = url.path_segments().and_then(|mut parts| parts.next_back()).map(file_name).unwrap_or_else(|| "file".into());
        let later = |what: &str| ChannelError::Later(format!("Slack (file): {what}"), None);
        let answer = self.http.get(url).bearer_auth(self.secrets.get("bot")).timeout(FILE_PATIENCE).send();
        let answer = answer.map_err(|e| later(if e.is_timeout() { "no answer in time" } else { "no connection" }))?;
        let status = answer.status();
        // Slack sends who may not read a file to its login page.
        if status.is_redirection() || matches!(status.as_u16(), 401 | 403) {
            return Err(refused("not allowed to read it. Give the app the scope files:read"));
        }
        if !status.is_success() {
            let say = self.secrets.hide(&format!("Slack (file): {status}"));
            return Err(if status.is_server_error() || status.as_u16() == 429 { ChannelError::Later(say, None) } else { ChannelError::Refused(say) });
        }
        let kind = answer.headers().get("Content-Type").and_then(|v| v.to_str().ok()).map(|v| v.split(';').next().unwrap_or(v).trim().to_owned());
        let bytes = limited(answer, MAX_FILE_BYTES).map_err(|e| match e {
            Some(_) => later("the connection broke"),
            None => refused("it is larger than 20 MB"),
        })?;
        Ok((bytes, name, kind.filter(|kind| !kind.is_empty())))
    }

    /// The text in pieces, then the card as blocks, then the files. Once a
    /// piece is posted, a failure of what follows is `Unsure`: sending the
    /// whole again would post that piece twice.
    fn send_message(&self, to: &Place, message: &OutgoingMessage) -> Result<String, ChannelError> {
        let mut posted: Option<String> = None;
        let after = |posted: &Option<String>, e: ChannelError| match (posted, e) {
            (Some(_), ChannelError::Later(error, _) | ChannelError::Refused(error)) => ChannelError::Unsure(format!("{error}; a part of it was posted")),
            (_, e) => e,
        };
        for part in split(&message.text) {
            posted = Some(self.post(to, &mrkdwn(&part), None).map_err(|e| after(&posted, e))?);
        }
        if let Some(card) = message.card.as_ref().filter(|card| !card_text(card).is_empty()) {
            let fallback: String = card_text(card).chars().take(MAX_CHARS).collect();
            posted = Some(self.post(to, &mrkdwn(&fallback), Some(blocks(card))).map_err(|e| after(&posted, e))?);
        }
        for file in &message.attachments {
            self.upload(to, file).map_err(|e| after(&posted, e))?;
            posted.get_or_insert_with(String::new);
        }
        posted.ok_or_else(|| ChannelError::Refused("Slack: there is nothing to send".into()))
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }
}

/// Reads at most `most` bytes. `Err(None)` when there are more.
pub(super) fn limited(mut answer: reqwest::blocking::Response, most: u64) -> Result<Vec<u8>, Option<io::Error>> {
    if answer.content_length().is_some_and(|length| length > most) {
        return Err(None);
    }
    let mut bytes = Vec::new();
    answer.by_ref().take(most + 1).read_to_end(&mut bytes).map_err(Some)?;
    match bytes.len() as u64 > most {
        true => Err(None),
        false => Ok(bytes),
    }
}

/// A name for a file without anything of a path or a header in it.
pub(super) fn file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last.chars().filter(|c| !c.is_control() && *c != '"').take(200).collect();
    let clean = clean.trim().trim_matches('.').to_owned();
    if clean.is_empty() { "file".into() } else { clean }
}

/// A `ts` as microseconds, to tell which of two is later.
fn ts_ms_exact(ts: &str) -> Option<u64> {
    let (seconds, part) = ts.split_once('.').unwrap_or((ts, ""));
    let micros = format!("{part:0<6}").get(..6)?.parse::<u64>().ok()?;
    seconds.parse::<u64>().ok()?.checked_mul(1_000_000)?.checked_add(micros)
}

/// When a message was written, to put it among others.
fn at(message: &Incoming) -> Option<u64> {
    message.external_id.as_deref().and_then(ts_ms_exact)
}

/// A card as Block Kit: a header for what it is called, sections for what it
/// says, and a context line for what could be done. Everything is escaped as
/// any text of a bot is.
fn blocks(card: &Value) -> Value {
    let (title, lines) = card_lines(card);
    let cut = |text: &str, most: usize| text.chars().take(most).collect::<String>();
    let mut blocks = Vec::new();
    if let Some(title) = title {
        blocks.push(json!({ "type": "header", "text": { "type": "plain_text", "text": cut(&title, MAX_HEADER_CHARS), "emoji": false } }));
    }
    let (actions, body): (Vec<&String>, Vec<&String>) = lines.iter().partition(|line| line.starts_with('['));
    // Sections of what fits in one, cut at line ends.
    let mut section = String::new();
    let mut sections = Vec::new();
    for line in body {
        let line = cut(line, MAX_BLOCK_CHARS);
        if !section.is_empty() && section.chars().count() + line.chars().count() + 1 > MAX_BLOCK_CHARS {
            sections.push(std::mem::take(&mut section));
        }
        if !section.is_empty() {
            section.push('\n');
        }
        section.push_str(&line);
    }
    sections.extend(Some(section).filter(|section| !section.is_empty()));
    for section in sections {
        blocks.push(json!({ "type": "section", "text": { "type": "mrkdwn", "text": mrkdwn(&section) } }));
    }
    if !actions.is_empty() {
        let said = actions.iter().map(|action| action.as_str()).collect::<Vec<_>>().join("  ");
        blocks.push(json!({ "type": "context", "elements": [{ "type": "mrkdwn", "text": mrkdwn(&cut(&said, MAX_BLOCK_CHARS)) }] }));
    }
    // Slack takes 50 blocks.
    blocks.truncate(50);
    json!(blocks)
}

/// What a person wrote or did to a message, if the event is that: a message,
/// an edit, a delete or a reaction. Joins and what apps say, this one included, are not.
fn incoming(payload: &Value, me: &str) -> Option<Incoming> {
    let event = &payload["event"];
    let text = |key: &str| event[key].as_str().filter(|text| !text.is_empty());
    let kind = text("type")?;
    if text("bot_id").is_some() {
        return None;
    }
    match (kind, text("subtype")) {
        ("reaction_added", _) => return reaction(event, me),
        ("message", Some("message_changed")) => return edit(event, me),
        ("message", Some("message_deleted")) => return delete(event, me),
        _ => {}
    }
    let plain_one = matches!(text("subtype"), None | Some("thread_broadcast" | "file_share"));
    if !matches!(kind, "message" | "app_mention") || !plain_one || event["hidden"] == true {
        return None;
    }
    let (channel, from, ts) = (text("channel")?, text("user")?, text("ts")?);
    if from == me {
        return None;
    }
    let direct = text("channel_type") == Some("im") || channel.starts_with('D');
    // A message that began a thread is in the channel, as it was when it came.
    let thread = text("thread_ts").filter(|thread| *thread != ts).map(str::to_owned);
    let said = event["text"].as_str().unwrap_or_default();
    let mentions_us = kind == "app_mention" || !me.is_empty() && said.contains(&format!("<@{me}"));
    let place = |thread: Option<String>| Place { channel: channel.to_owned(), thread };
    Some(Incoming {
        id: format!("{channel}:{ts}"),
        reply_to: place(thread.clone().or_else(|| (!direct).then(|| ts.to_owned()))),
        place: place(thread),
        from: from.to_owned(),
        text: plain(said, me),
        direct,
        mentions_us,
        kind: MessageKind::Message,
        external_id: Some(ts.to_owned()),
        target_id: None,
        reaction: None,
        attachments: files(event),
        at_ms: ts_ms_exact(ts).map(|at| at / 1000),
    })
}

/// The files of a message. One without an address to fetch it from (Slack
/// has not got it yet, or it is kept elsewhere) is left out.
fn files(message: &Value) -> Vec<IncomingAttachment> {
    let text = |file: &Value, key: &str| file[key].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let one = |file: &Value| {
        let id = text(file, "id")?;
        let url = text(file, "url_private_download").or_else(|| text(file, "url_private"))?;
        let name = text(file, "name").or_else(|| text(file, "title")).unwrap_or_else(|| id.clone());
        Some(IncomingAttachment { id, name: file_name(&name), mime_type: text(file, "mimetype"), size_bytes: file["size"].as_u64(), url })
    };
    message["files"].as_array().into_iter().flatten().filter_map(one).take(20).collect()
}

/// A message whose text was changed. Slack says the same when it only
/// added a preview or a reply; those are no edits.
fn edit(event: &Value, me: &str) -> Option<Incoming> {
    let (now, before) = (&event["message"], &event["previous_message"]);
    let text = |of: &Value, key: &str| of[key].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let (channel, from, ts) = (text(event, "channel")?, text(now, "user")?, text(now, "ts")?);
    let same = now["text"] == before["text"] && files(now) == files(before);
    if from == me || now["bot_id"].is_string() || matches!(now["subtype"].as_str(), Some(subtype) if subtype != "thread_broadcast" && subtype != "file_share") || same {
        return None;
    }
    let direct = text(event, "channel_type").as_deref() == Some("im") || channel.starts_with('D');
    let thread = text(now, "thread_ts").filter(|thread| *thread != ts);
    let said = now["text"].as_str().unwrap_or_default();
    // Each edit is an event of its own, with its own time.
    let when = text(event, "event_ts").or_else(|| text(event, "ts")).or_else(|| text(&now["edited"], "ts")).unwrap_or_default();
    let place = |thread: Option<String>| Place { channel: channel.clone(), thread };
    Some(Incoming {
        id: format!("{channel}:{ts}:edit:{when}"),
        reply_to: place(thread.clone().or_else(|| (!direct).then(|| ts.clone()))),
        place: place(thread),
        from,
        text: plain(said, me),
        direct,
        mentions_us: !me.is_empty() && said.contains(&format!("<@{me}")),
        kind: MessageKind::Edit,
        external_id: Some(ts.clone()),
        target_id: Some(ts),
        reaction: None,
        attachments: files(now),
        at_ms: ts_ms_exact(&when).map(|at| at / 1000),
    })
}

/// A message that was taken away. Slack does not say by whom, so it counts
/// as its writer's: what somebody else wrote is not theirs to take back here.
fn delete(event: &Value, me: &str) -> Option<Incoming> {
    let before = &event["previous_message"];
    let text = |of: &Value, key: &str| of[key].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let (channel, ts) = (text(event, "channel")?, text(event, "deleted_ts").or_else(|| text(before, "ts"))?);
    let from = text(before, "user")?;
    if from == me || before["bot_id"].is_string() {
        return None;
    }
    let direct = text(event, "channel_type").as_deref() == Some("im") || channel.starts_with('D');
    let thread = text(before, "thread_ts").filter(|thread| *thread != ts);
    let when = text(event, "event_ts").or_else(|| text(event, "ts")).unwrap_or_default();
    let place = |thread: Option<String>| Place { channel: channel.clone(), thread };
    Some(Incoming {
        id: format!("{channel}:{ts}:delete"),
        reply_to: place(thread.clone().or_else(|| (!direct).then(|| ts.clone()))),
        place: place(thread),
        from,
        direct,
        kind: MessageKind::Delete,
        target_id: Some(ts),
        at_ms: ts_ms_exact(&when).map(|at| at / 1000),
        ..Default::default()
    })
}

/// An emoji that somebody put on a message. Slack does not say which thread
/// the message is in, so the place is its channel.
fn reaction(event: &Value, me: &str) -> Option<Incoming> {
    let text = |of: &Value, key: &str| of[key].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let item = &event["item"];
    if item["type"] != "message" {
        return None;
    }
    let (channel, ts, from, emoji) = (text(item, "channel")?, text(item, "ts")?, text(event, "user")?, text(event, "reaction")?);
    if from == me {
        return None;
    }
    let direct = channel.starts_with('D');
    let when = text(event, "event_ts").unwrap_or_default();
    Some(Incoming {
        id: format!("{channel}:{ts}:reaction:{from}:{emoji}"),
        reply_to: Place { channel: channel.clone(), thread: (!direct).then(|| ts.clone()) },
        place: Place { channel, thread: None },
        from,
        direct,
        kind: MessageKind::Reaction,
        target_id: Some(ts),
        reaction: Some(emoji),
        at_ms: ts_ms_exact(&when).map(|at| at / 1000),
        ..Default::default()
    })
}

static MARKUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<([^<>|]*)(?:\|([^<>]*))?>").unwrap());

/// Slack's markup as a person reads it: `<https://a.b|label>` is `label (https://a.b)`.
fn plain(text: &str, me: &str) -> String {
    let text = MARKUP.replace_all(text, |found: &regex::Captures| {
        let (target, label) = (&found[1], found.get(2).map(|label| label.as_str()).filter(|label| !label.is_empty()));
        match target.chars().next() {
            Some('@') if &target[1..] == me => String::new(),
            Some('@' | '#') => label.map_or_else(|| target.to_owned(), |label| format!("{}{label}", &target[..1])),
            Some('!') => format!("@{}", label.unwrap_or(&target[1..]).trim_start_matches('@')),
            _ => match label.filter(|label| *label != target) {
                Some(label) => format!("{label} ({target})"),
                None => target.to_owned(),
            },
        }
    });
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&").trim().to_owned()
}

static BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*(\S(?:[^*\n]*\S)?)\*\*").unwrap());
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#{1,6} +(.+?)\s*#*$").unwrap());
static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\[\]\n]+)\]\(([^()\s]+)\)").unwrap());

/// Markdown as Slack writes it. Everything is escaped first, so a text cannot
/// mention `@channel` or a person, or hide an address behind a label.
fn mrkdwn(text: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut out = String::with_capacity(text.len());
    // Every second piece is code: between fences, and in them between single marks.
    for (i, block) in text.split("```").enumerate() {
        if i > 0 {
            out.push_str("```");
        }
        if i % 2 == 1 {
            out.push_str(block);
            continue;
        }
        for (i, piece) in block.split('`').enumerate() {
            if i > 0 {
                out.push('`');
            }
            if i % 2 == 1 {
                out.push_str(piece);
                continue;
            }
            let piece = HEADING.replace_all(piece, |found: &regex::Captures| format!("**{}**", found[1].replace("**", "")));
            let piece = LINK.replace_all(&piece, |found: &regex::Captures| match found[1] == found[2] {
                true => found[1].to_owned(),
                false => format!("{} ({})", &found[1], &found[2]),
            });
            out.push_str(&BOLD.replace_all(&piece, "*$1*"));
        }
    }
    out
}

fn split(text: &str) -> Vec<String> {
    split_by(text, MAX_CHARS, MAX_PARTS)
}

/// At line ends where there are some; a code block that is cut goes on as one.
pub(super) fn split_by(text: &str, max_chars: usize, max_parts: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let (mut part, mut chars, mut fenced) = (String::new(), 0, false);
    for line in text.trim().split_inclusive('\n') {
        let mut line = line;
        while !line.is_empty() {
            let left = max_chars - chars;
            let count = line.chars().count();
            if count <= left {
                part.push_str(line);
                chars += count;
                break;
            }
            // Only a line that fits nowhere is cut itself.
            if count > max_chars {
                let at = line.char_indices().nth(left).map_or(line.len(), |(at, _)| at);
                part.push_str(&line[..at]);
                line = &line[at..];
            }
            if fenced {
                part.push_str("\n```");
            }
            parts.push(std::mem::take(&mut part));
            part.push_str(if fenced { "```\n" } else { "" });
            chars = 0;
        }
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
    }
    parts.push(part);
    parts.retain(|part| !part.trim().is_empty());
    if parts.len() > max_parts {
        parts.truncate(max_parts);
        parts.push("(There is more in Nightherd.)".into());
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(event: Value) -> Option<Incoming> {
        incoming(&json!({ "event": event }), "UBOT")
    }

    #[test]
    fn only_what_people_write_comes_in() {
        let message = |more: Value| {
            let mut message = json!({"type": "message", "channel": "C1", "user": "U1", "ts": "10.1", "text": "hi", "channel_type": "channel"});
            message.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            event(message)
        };
        let place = |thread: Option<&str>| Place { channel: "C1".into(), thread: thread.map(str::to_owned) };
        let first = message(json!({})).unwrap();
        assert_eq!((&first.id[..], &first.place, &first.reply_to), ("C1:10.1", &place(None), &place(Some("10.1"))));
        assert!(!first.mentions_us && !first.direct);
        let later = message(json!({"thread_ts": "9.0", "ts": "10.2"})).unwrap();
        assert_eq!((later.place, later.reply_to), (place(Some("9.0")), place(Some("9.0"))));
        let mention = message(json!({"text": "<@UBOT> look"})).unwrap();
        assert_eq!((mention.mentions_us, &mention.text[..]), (true, "look"));
        // The same message as another event has the same id.
        let again = message(json!({"type": "app_mention", "text": "<@UBOT> look"})).unwrap();
        assert_eq!((again.mentions_us, again.id), (true, mention.id));
        let direct = message(json!({"channel": "D1", "channel_type": "im"})).unwrap();
        assert_eq!((direct.direct, direct.reply_to.thread), (true, None));
        for other in [
            json!({"bot_id": "B1"}), json!({"user": "UBOT"}), json!({"user": null}), json!({"subtype": "message_changed"}),
            json!({"subtype": "bot_message"}), json!({"subtype": "channel_join"}), json!({"type": "reaction_added"}), json!({"hidden": true}),
        ] {
            assert_eq!(message(other.clone()), None, "{other}");
        }
    }

    #[test]
    fn slacks_markup_is_read_and_written() {
        assert_eq!(plain("<@UBOT> see <https://a.b/c|the docs>, <https://x.y>, <#C2|general> &amp; <@U2>; 1 &lt; 2 <!here>", "UBOT"),
            "see the docs (https://a.b/c), https://x.y, #general & @U2; 1 < 2 @here");
        assert_eq!(mrkdwn("# Title\n**Done**: see [docs](https://a.b) & `a<b **c**`\n```\n**x** <!channel>\n```\n- one"),
            "*Title*\n*Done*: see docs (https://a.b) &amp; `a&lt;b **c**`\n```\n**x** &lt;!channel&gt;\n```\n- one");
        // Nobody is called, and no address is hidden.
        assert_eq!(mrkdwn("<!channel> <@U1> <https://evil|https://good>"), "&lt;!channel&gt; &lt;@U1&gt; &lt;https://evil|https://good&gt;");
    }

    #[test]
    fn long_texts_are_cut_where_lines_end() {
        assert_eq!(split(" short "), ["short"]);
        assert!(split("  \n").is_empty());
        let lines = "긴 줄입니다\n".repeat(600);
        let parts = split(&lines);
        assert!(parts.len() == 2 && parts.iter().all(|p| p.chars().count() <= MAX_CHARS && p.starts_with("긴 줄")));
        assert_eq!(parts.concat(), lines.trim());
        let code = format!("Look:\n```\n{}```\nEnd", "let a = 1;\n".repeat(400));
        let parts = split(&code);
        assert!(parts.len() > 1 && parts.iter().all(|p| p.matches("```").count() % 2 == 0), "{parts:?}");
        let endless = split(&"x".repeat(100_000));
        assert!(endless.len() == MAX_PARTS + 1 && endless.last().unwrap().contains("more in Nightherd"));
    }

    use std::collections::{BTreeMap, VecDeque};
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const BOT: &str = "xoxb-1-made-up";

    fn tokens() -> Secrets {
        Secrets::new(super::super::Messenger::Slack, [("app".into(), "xapp-1-A-made-up".into()), ("bot".into(), BOT.into())].into()).unwrap()
    }

    /// One request as the stand-in got it.
    #[derive(Clone, Debug)]
    struct Request {
        path: String,
        token: String,
        kind: String,
        body: Vec<u8>,
    }

    impl Request {
        /// The arguments of a form.
        fn form(&self) -> BTreeMap<String, String> {
            reqwest::Url::parse(&format!("http://x/?{}", String::from_utf8_lossy(&self.body))).unwrap().query_pairs().into_owned().collect()
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    /// A stand-in for Slack's Web API and its files on this machine. What a
    /// path answers is taken from its queue; without one, `auth.test` is the
    /// app and the rest is fine.
    struct Stand {
        address: String,
        requests: Arc<Mutex<Vec<Request>>>,
        answers: Arc<Mutex<Answers>>,
    }

    /// By path: status and body, in the order they are given.
    type Answers = BTreeMap<String, VecDeque<(u16, Vec<u8>)>>;

    impl Stand {
        fn start() -> Self {
            let web = TcpListener::bind("127.0.0.1:0").unwrap();
            let stand = Self { address: format!("http://{}", web.local_addr().unwrap()), requests: Arc::default(), answers: Arc::default() };
            let (requests, answers) = (stand.requests.clone(), stand.answers.clone());
            std::thread::spawn(move || {
                for stream in web.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let (mut bytes, mut buffer) = (Vec::new(), [0; 8192]);
                    let request = loop {
                        let Some(n) = stream.read(&mut buffer).ok().filter(|n| *n > 0) else { break None };
                        bytes.extend(&buffer[..n]);
                        let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else { continue };
                        let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
                        let header = |name: &str| head.lines().find_map(|line| line.split_once(": ").filter(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_owned()));
                        let length: usize = header("content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
                        if bytes.len() < end + 4 + length {
                            continue;
                        }
                        let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                        let (token, kind) = (header("authorization").unwrap_or_default(), header("content-type").unwrap_or_default());
                        break Some(Request { path, token, kind, body: bytes[end + 4..end + 4 + length].to_vec() });
                    };
                    let Some(request) = request else { continue };
                    let queued = answers.lock().unwrap().get_mut(&request.path).and_then(VecDeque::pop_front);
                    let (status, answer) = queued.unwrap_or_else(|| match &request.path[..] {
                        "/api/auth.test" => (200, json!({"ok": true, "user_id": "UBOT"}).to_string().into_bytes()),
                        _ => (200, json!({"ok": true, "ts": "99.1"}).to_string().into_bytes()),
                    });
                    let kind = if request.path.starts_with("/files/") { "application/pdf; charset=binary" } else { "application/json" };
                    requests.lock().unwrap().push(request);
                    let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: {kind}\r\nConnection: close\r\n\r\n", answer.len());
                    let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&answer));
                }
            });
            stand
        }

        fn slack(&self) -> Slack {
            Slack::new(tokens(), format!("{}/api", self.address)).unwrap()
        }

        fn answer(&self, path: &str, status: u16, body: impl Into<Vec<u8>>) {
            self.answers.lock().unwrap().entry(path.to_owned()).or_default().push_back((status, body.into()));
        }

        fn says(&self, method: &str, answer: Value) {
            self.answer(&format!("/api/{method}"), 200, answer.to_string());
        }

        fn asked(&self, path: &str) -> Vec<Request> {
            self.requests.lock().unwrap().iter().filter(|request| request.path == path).cloned().collect()
        }
    }

    fn place(thread: Option<&str>) -> Place {
        Place { channel: "C1".into(), thread: thread.map(str::to_owned) }
    }

    #[test]
    fn files_come_with_a_message() {
        let with = event(json!({
            "type": "message", "subtype": "file_share", "channel": "C1", "user": "U1", "ts": "1700000000.000100", "text": "the report",
            "files": [
                {"id": "F1", "name": "../q3 report.pdf", "mimetype": "application/pdf", "size": 1234, "url_private": "https://files.slack.com/files-pri/T1-F1/q3.pdf",
                    "url_private_download": "https://files.slack.com/files-pri/T1-F1/download/q3.pdf"},
                {"id": "F2", "title": "A note", "url_private": "https://files.slack.com/files-pri/T1-F2/note"},
                // Not there yet, or kept elsewhere: nothing to fetch.
                {"id": "F3", "name": "later.png", "mode": "hidden_by_limit"},
                {"name": "no id", "url_private": "https://files.slack.com/x"},
            ],
        }))
        .unwrap();
        assert_eq!((with.kind, with.external_id.as_deref(), with.at_ms), (MessageKind::Message, Some("1700000000.000100"), Some(1_700_000_000_000)));
        assert_eq!(with.attachments, [
            IncomingAttachment { id: "F1".into(), name: "q3 report.pdf".into(), mime_type: Some("application/pdf".into()), size_bytes: Some(1234),
                url: "https://files.slack.com/files-pri/T1-F1/download/q3.pdf".into() },
            IncomingAttachment { id: "F2".into(), name: "A note".into(), mime_type: None, size_bytes: None, url: "https://files.slack.com/files-pri/T1-F2/note".into() },
        ]);
        // A message that began a thread is still in the channel.
        let parent = event(json!({"type": "message", "channel": "C1", "user": "U1", "ts": "10.1", "thread_ts": "10.1", "text": "hi", "reply_count": 2})).unwrap();
        assert_eq!((parent.place, parent.reply_to), (place(None), place(Some("10.1"))));
    }

    #[test]
    fn edits_deletes_and_reactions_say_what_they_are_about() {
        let changed = |now: Value, before: Value| {
            event(json!({"type": "message", "subtype": "message_changed", "channel": "C1", "channel_type": "channel", "ts": "12.5", "event_ts": "12.5",
                "message": now, "previous_message": before}))
        };
        let before = json!({"type": "message", "user": "U1", "ts": "10.1", "text": "hi"});
        let edit = changed(json!({"type": "message", "user": "U1", "ts": "10.1", "text": "hi <@UBOT>!", "edited": {"user": "U1", "ts": "12.4"}}), before.clone()).unwrap();
        assert_eq!((edit.kind, edit.target_id.as_deref(), edit.external_id.as_deref(), &edit.text[..]), (MessageKind::Edit, Some("10.1"), Some("10.1"), "hi !"));
        assert_eq!((&edit.id[..], &edit.from[..], edit.mentions_us, &edit.place, &edit.reply_to), ("C1:10.1:edit:12.5", "U1", true, &place(None), &place(Some("10.1"))));
        let in_thread = changed(json!({"user": "U1", "ts": "10.2", "thread_ts": "10.1", "text": "more"}), json!({"user": "U1", "ts": "10.2", "thread_ts": "10.1", "text": "mor"})).unwrap();
        assert_eq!((in_thread.place, in_thread.target_id.as_deref()), (place(Some("10.1")), Some("10.2")));
        // Slack says "changed" also when it adds a preview or counts a reply; and what apps change, this one included, is theirs.
        for (now, before) in [
            (json!({"user": "U1", "ts": "10.1", "text": "hi", "reply_count": 1}), before.clone()),
            (json!({"user": "UBOT", "ts": "10.1", "text": "new"}), json!({"user": "UBOT", "ts": "10.1", "text": "old"})),
            (json!({"user": "U1", "bot_id": "B1", "ts": "10.1", "text": "new"}), before.clone()),
            (json!({"subtype": "tombstone", "user": "USLACKBOT", "ts": "10.1", "text": "This message was deleted."}), before.clone()),
            (json!({"ts": "10.1", "text": "nobody's"}), before.clone()),
        ] {
            assert_eq!(changed(now.clone(), before), None, "{now}");
        }

        let deleted = |before: Value| {
            event(json!({"type": "message", "subtype": "message_deleted", "channel": "C1", "ts": "13.0", "event_ts": "13.0", "deleted_ts": "10.1", "hidden": true,
                "previous_message": before}))
        };
        let delete = deleted(before.clone()).unwrap();
        assert_eq!((delete.kind, delete.target_id.as_deref(), &delete.from[..], &delete.text[..]), (MessageKind::Delete, Some("10.1"), "U1", ""));
        assert_eq!((&delete.id[..], delete.external_id, &delete.place), ("C1:10.1:delete", None, &place(None)));
        assert_eq!(deleted(json!({"user": "UBOT", "ts": "10.1"})), None);
        assert_eq!(deleted(json!({"bot_id": "B1", "ts": "10.1"})), None);

        let reacted = |more: Value| {
            let mut reacted = json!({"type": "reaction_added", "user": "U1", "reaction": "thumbsup", "item_user": "UBOT", "event_ts": "14.0",
                "item": {"type": "message", "channel": "C1", "ts": "10.1"}});
            reacted.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            event(reacted)
        };
        let reaction = reacted(json!({})).unwrap();
        assert_eq!((reaction.kind, reaction.target_id.as_deref(), reaction.reaction.as_deref()), (MessageKind::Reaction, Some("10.1"), Some("thumbsup")));
        assert_eq!((&reaction.id[..], &reaction.from[..], &reaction.place, reaction.at_ms), ("C1:10.1:reaction:U1:thumbsup", "U1", &place(None), Some(14_000)));
        assert_eq!(reacted(json!({"user": "UBOT"})), None);
        assert_eq!(reacted(json!({"item": {"type": "file", "file": "F1"}})), None);
        assert_eq!(reacted(json!({"reaction": null})), None);
    }

    #[test]
    fn what_was_missed_is_fetched_oldest_first() {
        let stand = Stand::start();
        let slack = stand.slack();
        // Slack gives the newest first.
        stand.says("conversations.history", json!({"ok": true, "has_more": false, "messages": [
            {"type": "message", "user": "U2", "ts": "1700000300.000000", "text": "<@UBOT> third"},
            {"type": "message", "subtype": "channel_join", "user": "U3", "ts": "1700000250.000000", "text": "joined"},
            {"type": "message", "user": "U1", "ts": "1700000200.000000", "thread_ts": "1700000200.000000", "reply_count": 2, "text": "second",
                "files": [{"id": "F1", "name": "a.txt", "url_private": "https://files.slack.com/a.txt"}]},
            {"type": "message", "bot_id": "B1", "ts": "1700000150.000000", "text": "an app"},
            {"type": "message", "user": "U1", "ts": "1700000100.000000", "text": "first"},
        ]}));
        stand.says("conversations.replies", json!({"ok": true, "messages": [
            {"type": "message", "user": "U1", "ts": "1700000200.000000", "thread_ts": "1700000200.000000", "reply_count": 2, "text": "second"},
            {"type": "message", "user": "U2", "ts": "1700000210.000000", "thread_ts": "1700000200.000000", "text": "a reply"},
            {"type": "message", "user": "UBOT", "ts": "1700000220.000000", "thread_ts": "1700000200.000000", "text": "our own"},
        ]}));
        let missed = slack.backfill(&place(None), Some("1700000050.000000"), 50).unwrap();
        let read: Vec<_> = missed.iter().map(|m| (&m.id[..], &m.text[..], m.place.thread.as_deref(), m.reply_to.thread.as_deref())).collect();
        assert_eq!(read, [
            ("C1:1700000100.000000", "first", None, Some("1700000100.000000")),
            ("C1:1700000200.000000", "second", None, Some("1700000200.000000")),
            ("C1:1700000210.000000", "a reply", Some("1700000200.000000"), Some("1700000200.000000")),
            ("C1:1700000300.000000", "third", None, Some("1700000300.000000")),
        ]);
        assert!(missed[3].mentions_us && missed[1].attachments.len() == 1 && missed.iter().all(|m| m.kind == MessageKind::Message));
        assert_eq!(missed[0].at_ms, Some(1_700_000_100_000));

        let history = stand.asked("/api/conversations.history");
        // Once for what is new, and once for what was edited of what is not.
        assert_eq!((history.len(), &history[0].token[..], &history[0].kind[..]), (2, "Bearer xoxb-1-made-up", "application/x-www-form-urlencoded"));
        assert_eq!(history[0].form(), arguments(&[("channel", "C1"), ("limit", "200"), ("oldest", "1700000050.000000")]));
        assert_eq!(history[1].form(), arguments(&[("channel", "C1"), ("inclusive", "true"), ("latest", "1700000050.000000"), ("limit", "50")]));
        let replies = stand.asked("/api/conversations.replies");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].form(), arguments(&[("channel", "C1"), ("limit", "200"), ("oldest", "1700000050.000000"), ("ts", "1700000200.000000")]));
    }

    #[test]
    fn a_thread_is_caught_up_by_itself_and_never_from_before_its_cursor() {
        let stand = Stand::start();
        let slack = stand.slack();
        // A thread always comes with its first message, however old.
        let thread = json!({"ok": true, "messages": [
            {"type": "message", "user": "U1", "ts": "1700000200.000000", "thread_ts": "1700000200.000000", "reply_count": 3, "text": "the first"},
            {"type": "message", "user": "U2", "ts": "1700000210.000100", "thread_ts": "1700000200.000000", "text": "seen already"},
            {"type": "message", "user": "U2", "ts": "1700000210.000200", "thread_ts": "1700000200.000000", "text": "new"},
            {"type": "message", "user": "U1", "ts": "1700000215.000000", "thread_ts": "1700000200.000000", "text": "newer"},
        ]});
        stand.says("conversations.replies", thread.clone());
        let missed = slack.backfill(&place(Some("1700000200.000000")), Some("1700000210.000100"), 50).unwrap();
        assert_eq!(missed.iter().map(|m| &m.text[..]).collect::<Vec<_>>(), ["new", "newer"]);
        assert!(stand.asked("/api/conversations.history").is_empty());
        // Of more than were asked for, the oldest, for the rest to follow; and no more than Slack advises are asked for at once.
        stand.says("conversations.replies", thread);
        let missed = slack.backfill(&place(Some("1700000200.000000")), Some("1700000200.000000"), 2).unwrap();
        assert_eq!(missed.iter().map(|m| &m.text[..]).collect::<Vec<_>>(), ["seen already", "new"]);
        slack.backfill(&place(None), None, 100_000).unwrap();
        let history = stand.asked("/api/conversations.history");
        assert_eq!((history[0].form().get("limit").map(String::as_str), history[0].form().contains_key("oldest")), (Some("200"), false));

        // What Slack refuses says what to do, and nothing is lost by asking again later.
        stand.says("conversations.history", json!({"ok": false, "error": "missing_scope", "needed": "channels:history"}));
        assert_eq!(slack.backfill(&place(None), None, 10), Err(ChannelError::Refused("Slack (conversations.history): missing_scope. Give the app the scope channels:history".into())));
        stand.answer("/api/conversations.history", 503, "down");
        assert!(matches!(slack.backfill(&place(None), None, 10), Err(ChannelError::Later(_, None))));
    }

    fn arguments(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())).collect()
    }

    /// A `ts`, so many seconds on.
    fn ts(n: u64) -> String {
        format!("{}.000000", 1_700_000_000 + n)
    }

    fn wrote(n: u64, text: &str) -> Value {
        json!({"type": "message", "user": "U1", "ts": ts(n), "text": text})
    }

    fn texts(missed: &[Incoming]) -> Vec<&str> {
        missed.iter().map(|m| &m.text[..]).collect()
    }

    #[test]
    fn of_more_than_fit_the_oldest_come_and_the_rest_the_next_time() {
        let stand = Stand::start();
        let slack = stand.slack();
        // Slack gives the newest page first: all pages are read for the oldest.
        stand.says("conversations.history", json!({"ok": true, "has_more": true, "response_metadata": {"next_cursor": "page2"}, "messages": [wrote(500, "five"), wrote(400, "four")]}));
        stand.says("conversations.history", json!({"ok": true, "has_more": false, "messages": [wrote(300, "three"), wrote(200, "two"), wrote(100, "one")]}));
        let missed = slack.backfill(&place(None), None, 2).unwrap();
        assert_eq!(texts(&missed), ["one", "two"]);
        let history = stand.asked("/api/conversations.history");
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].form(), arguments(&[("channel", "C1"), ("cursor", "page2"), ("limit", "200")]));
        // Read on from the last one, nothing is passed over.
        stand.says("conversations.history", json!({"ok": true, "messages": [wrote(500, "five"), wrote(400, "four"), wrote(300, "three")]}));
        let missed = slack.backfill(&place(None), missed[1].external_id.as_deref(), 2).unwrap();
        assert_eq!(texts(&missed), ["three", "four"]);
        assert_eq!(stand.asked("/api/conversations.history")[2].form().get("oldest"), Some(&ts(200)));
    }

    #[test]
    fn a_channel_with_more_pages_than_are_read_is_not_taken_for_caught_up() {
        let stand = Stand::start();
        let slack = stand.slack();
        // The newest first, one to a page.
        let page = |n: usize, more: bool| {
            let next = if more { json!({"next_cursor": format!("page{n}")}) } else { json!({}) };
            json!({"ok": true, "has_more": more, "response_metadata": next, "messages": [wrote(100 + n as u64, &format!("at {n}"))]})
        };
        // Many pages are read to their end for the oldest, and only those are kept.
        let pages = 120;
        for n in (1..=pages).rev() {
            stand.says("conversations.history", page(n, n > 1));
        }
        let missed = slack.backfill(&place(None), Some(&ts(50)), 2).unwrap();
        assert_eq!(texts(&missed), ["at 1", "at 2"]);
        let before = stand.asked("/api/conversations.history").len();
        // Pages without end: what was read is the newest, not what comes
        // after the cursor. None of it is given, or it would be read on from.
        for n in (1..=MAX_PAGES).rev() {
            stand.says("conversations.history", page(n + 1_000, true));
        }
        let error = slack.backfill(&place(None), Some(&ts(50)), 2).unwrap_err();
        assert!(matches!(&error, ChannelError::Refused(why) if why.contains("too many to catch up with")), "{error}");
        assert_eq!(stand.asked("/api/conversations.history").len() - before, MAX_PAGES);
        // A thread comes oldest first: its first ones are what comes next, however many follow.
        stand.says("conversations.replies", json!({"ok": true, "has_more": true, "response_metadata": {"next_cursor": "more"}, "messages": [
            {"type": "message", "user": "U1", "ts": ts(60), "thread_ts": ts(40), "text": "first"},
            {"type": "message", "user": "U1", "ts": ts(70), "thread_ts": ts(40), "text": "second"},
        ]}));
        let replies = slack.backfill(&place(Some(&ts(40))), Some(&ts(50)), 2).unwrap();
        assert_eq!(texts(&replies), ["first", "second"]);
    }

    #[test]
    fn a_thread_that_goes_on_after_the_last_one_given_is_asked_for_again() {
        let stand = Stand::start();
        let slack = stand.slack();
        let began = json!({"type": "message", "user": "U1", "ts": ts(100), "thread_ts": ts(100), "reply_count": 2, "text": "began"});
        let reply = |n: u64, text: &str| json!({"type": "message", "user": "U2", "ts": ts(n), "thread_ts": ts(100), "text": text});
        stand.says("conversations.history", json!({"ok": true, "messages": [wrote(300, "three"), wrote(200, "two"), began.clone()]}));
        stand.says("conversations.replies", json!({"ok": true, "messages": [began.clone(), reply(150, "early"), reply(350, "late")]}));
        let missed = slack.backfill(&place(None), None, 3).unwrap();
        // The late reply is after a message that did not fit, so it waits for that one.
        assert_eq!(texts(&missed), ["began", "early", "two"]);

        // The thread began before the cursor now, so the channel's history no longer names it.
        stand.says("conversations.history", json!({"ok": true, "messages": [wrote(300, "three")]}));
        stand.says("conversations.replies", json!({"ok": true, "messages": [began.clone(), reply(350, "late")]}));
        let missed = slack.backfill(&place(None), Some(&ts(200)), 3).unwrap();
        assert_eq!(texts(&missed), ["three", "late"]);
        assert_eq!(missed[1].place, place(Some(&ts(100))));
        let replies = stand.asked("/api/conversations.replies");
        assert_eq!(replies[1].form(), arguments(&[("channel", "C1"), ("limit", "200"), ("oldest", &ts(200)), ("ts", &ts(100))]));
        // That was all of it: it is not asked for a third time.
        assert_eq!(slack.backfill(&place(None), Some(&ts(350)), 3), Ok(Vec::new()));
        assert_eq!(stand.asked("/api/conversations.replies").len(), 2);
    }

    #[test]
    fn a_thread_that_went_on_and_is_gone_keeps_nothing_back() {
        let stand = Stand::start();
        let slack = stand.slack();
        let began = json!({"type": "message", "user": "U1", "ts": ts(100), "thread_ts": ts(100), "reply_count": 1, "text": "began"});
        stand.says("conversations.history", json!({"ok": true, "messages": [wrote(200, "two"), began.clone()]}));
        stand.says("conversations.replies", json!({"ok": true, "messages": [began, {"type": "message", "user": "U2", "ts": ts(350), "thread_ts": ts(100), "text": "late"}]}));
        assert_eq!(texts(&slack.backfill(&place(None), None, 1).unwrap()), ["began"]);
        // It was deleted meanwhile: the channel is read all the same, and the thread is let go.
        stand.says("conversations.history", json!({"ok": true, "messages": [wrote(200, "two")]}));
        stand.says("conversations.replies", json!({"ok": false, "error": "thread_not_found"}));
        assert_eq!(texts(&slack.backfill(&place(None), Some(&ts(100)), 1).unwrap()), ["two"]);
        slack.backfill(&place(None), Some(&ts(200)), 1).unwrap();
        assert_eq!(stand.asked("/api/conversations.replies").len(), 2);
    }

    #[test]
    fn threads_beyond_those_looked_into_wait_with_all_that_follows_them() {
        let stand = Stand::start();
        let slack = stand.slack();
        let parent = |n: u64| json!({"type": "message", "user": "U1", "ts": ts(n), "thread_ts": ts(n), "reply_count": 1, "text": format!("thread {n}")});
        let mut messages: Vec<Value> = (1..=MAX_THREADS as u64 + 2).map(parent).collect();
        messages.insert(3, wrote(0, "plain"));
        messages.push(wrote(90, "after them"));
        stand.says("conversations.history", json!({"ok": true, "messages": messages}));
        let missed = slack.backfill(&place(None), None, 200).unwrap();
        // The plain one and twenty threads. The twenty-first is not given without its replies, and nothing after it.
        assert_eq!(missed.len(), MAX_THREADS + 1);
        assert_eq!((missed[0].text.as_str(), missed.last().unwrap().text.as_str()), ("plain", "thread 20"));
        assert_eq!(stand.asked("/api/conversations.replies").len(), MAX_THREADS);
    }

    #[test]
    fn what_was_edited_while_nobody_listened_comes_as_an_edit() {
        let stand = Stand::start();
        let slack = stand.slack();
        stand.says("conversations.history", json!({"ok": true, "messages": [wrote(200, "new")]}));
        // The last ones from before, as they are now.
        stand.says("conversations.history", json!({"ok": true, "messages": [
            {"type": "message", "user": "U1", "ts": ts(90), "text": "now it says this", "edited": {"user": "U1", "ts": ts(150)}},
            {"type": "message", "user": "U1", "ts": ts(80), "text": "edited before", "edited": {"user": "U1", "ts": ts(85)}},
            {"type": "message", "user": "UBOT", "ts": ts(70), "text": "our own", "edited": {"user": "UBOT", "ts": ts(160)}},
            wrote(60, "never edited"),
        ]}));
        let missed = slack.backfill(&place(None), Some(&ts(100)), 200).unwrap();
        assert_eq!(texts(&missed), ["now it says this", "new"]);
        let edit = &missed[0];
        assert_eq!((edit.kind, edit.target_id.as_ref(), &edit.from[..], edit.at_ms), (MessageKind::Edit, Some(&ts(90)), "U1", Some(1_700_000_150_000)));
        assert_eq!(missed[1].kind, MessageKind::Message);
        // A thread is not asked that.
        stand.says("conversations.replies", json!({"ok": true, "messages": []}));
        assert_eq!(slack.backfill(&place(Some(&ts(50))), Some(&ts(100)), 200), Ok(Vec::new()));
        assert_eq!(stand.asked("/api/conversations.history").len(), 2);
    }

    #[test]
    fn a_card_goes_out_as_blocks_with_its_text_beside() {
        let stand = Stand::start();
        let slack = stand.slack();
        let card = json!({
            "title": "Deploy <!channel>", "body": "Ready to **go**.", "fields": [{"label": "Env", "value": "prod"}],
            "actions": [{"label": "Open", "url": "https://a.b/c"}, {"label": "Later"}],
        });
        let message = OutgoingMessage { text: "Here it is.".into(), card: Some(card.clone()), ..Default::default() };
        assert_eq!(slack.send_message(&place(Some("10.1")), &message).unwrap(), "99.1");
        let posted: Vec<Value> = stand.asked("/api/chat.postMessage").iter().map(Request::json).collect();
        assert_eq!(posted.len(), 2);
        assert_eq!((&posted[0]["text"], &posted[0]["blocks"], &posted[0]["thread_ts"]), (&json!("Here it is."), &json!(null), &json!("10.1")));
        assert_eq!(posted[1]["thread_ts"], json!("10.1"));
        // What shows where blocks do not: a notification, an old client.
        assert_eq!(posted[1]["text"], json!("Deploy &lt;!channel&gt;\nReady to *go*.\nEnv: prod\n[Open]: https://a.b/c\n[Later]"));
        assert_eq!(posted[1]["blocks"], json!([
            {"type": "header", "text": {"type": "plain_text", "text": "Deploy <!channel>", "emoji": false}},
            {"type": "section", "text": {"type": "mrkdwn", "text": "Ready to *go*.\nEnv: prod"}},
            {"type": "context", "elements": [{"type": "mrkdwn", "text": "[Open]: https://a.b/c  [Later]"}]},
        ]));
        assert_eq!(posted[1]["unfurl_links"], json!(false));

        // The card alone, and a long one in sections that Slack takes.
        let long = json!({"kind": "items", "items": (0..20).map(|i| json!({"text": format!("{i} {}", "x".repeat(290))})).collect::<Vec<_>>()});
        slack.send_message(&place(None), &OutgoingMessage { card: Some(long), ..Default::default() }).unwrap();
        let posted = stand.asked("/api/chat.postMessage")[2].json();
        let sections = posted["blocks"].as_array().unwrap();
        assert!(sections.len() == 3 && sections.iter().all(|s| s["type"] == "section" && s["text"]["text"].as_str().unwrap().chars().count() <= 3000), "{posted}");
        assert!(posted["text"].as_str().unwrap().chars().count() <= 3000);

        // Nothing at all, or a card with nothing to show, is nothing to send.
        for nothing in [OutgoingMessage::default(), OutgoingMessage { card: Some(json!({"kind": "odd"})), ..Default::default() }] {
            assert!(matches!(slack.send_message(&place(None), &nothing), Err(ChannelError::Refused(_))));
        }
        // Once the text is out, a card that fails may not send it all again by itself.
        stand.says("chat.postMessage", json!({"ok": true, "ts": "1.1"}));
        stand.says("chat.postMessage", json!({"ok": false, "error": "invalid_blocks"}));
        let error = slack.send_message(&place(None), &OutgoingMessage { text: "Hi.".into(), card: Some(card), ..Default::default() }).unwrap_err();
        assert_eq!(error, ChannelError::Unsure("Slack (chat.postMessage): invalid_blocks; a part of it was posted".into()));
    }

    #[test]
    fn the_bots_token_goes_with_a_file_only_to_slack() {
        // The real Slack: its own hosts by https, and nothing else. None of these is asked.
        let real = Slack::new(tokens(), API.into()).unwrap();
        for good in ["https://files.slack.com/files-pri/T1-F1/download/a.pdf", "https://acme.slack.com/files/U1/F1/a.pdf", "https://slack.com/x"] {
            assert!(real.ours(good).is_some(), "{good}");
        }
        for other in [
            "http://files.slack.com/a.pdf", "https://files.slack.com.example.com/a.pdf", "https://example.com/files.slack.com/a.pdf", "https://notslack.com/a",
            "https://files.slack.com@example.com/a.pdf", "https://user:pass@files.slack.com/a.pdf", "https://example.com/?x=.slack.com", "http://127.0.0.1:9/a.pdf",
            "http://localhost:9/a.pdf", "file:///etc/passwd", "ftp://files.slack.com/a", "//files.slack.com/a", "F123", "",
        ] {
            assert!(real.ours(other).is_none(), "{other}");
            let error = real.fetch_file(other).unwrap_err();
            assert!(matches!(&error, ChannelError::Refused(error) if error.contains("not Slack's") && !error.contains("xoxb")), "{other}: {error:?}");
        }

        // With a stand-in, only this machine: the made-up token does not go to Slack either.
        let stand = Stand::start();
        let slack = stand.slack();
        for other in ["https://files.slack.com/a.pdf", "http://example.com/a.pdf", "https://127.0.0.1:9/a.pdf", "http://127.0.0.1.example.com/a.pdf"] {
            assert!(matches!(slack.fetch_file(other), Err(ChannelError::Refused(_))), "{other}");
        }
        assert!(stand.requests.lock().unwrap().is_empty());

        stand.answer("/files/T1-F1/download/q3%20report.pdf", 200, &b"%PDF-1.7\n"[..]);
        let (bytes, name, kind) = slack.fetch_file(&format!("{}/files/T1-F1/download/q3%20report.pdf", stand.address)).unwrap();
        assert_eq!((&bytes[..], &name[..], kind.as_deref()), (&b"%PDF-1.7\n"[..], "q3%20report.pdf", Some("application/pdf")));
        assert_eq!(stand.asked("/files/T1-F1/download/q3%20report.pdf")[0].token, format!("Bearer {BOT}"));

        // Slack sends who may not read a file to its login page; that is not followed.
        stand.answer("/files/private.pdf", 302, "");
        let error = slack.fetch_file(&format!("{}/files/private.pdf", stand.address)).unwrap_err();
        assert_eq!(error, ChannelError::Refused("Slack (file): not allowed to read it. Give the app the scope files:read".into()));
        stand.answer("/files/gone.pdf", 404, "");
        assert_eq!(slack.fetch_file(&format!("{}/files/gone.pdf", stand.address)), Err(ChannelError::Refused("Slack (file): 404 Not Found".into())));
        stand.answer("/files/busy.pdf", 503, "");
        assert!(matches!(slack.fetch_file(&format!("{}/files/busy.pdf", stand.address)), Err(ChannelError::Later(_, None))));
        let nobody = Slack::new(tokens(), "http://127.0.0.1:1/api".into()).unwrap();
        assert_eq!(nobody.fetch_file("http://127.0.0.1:1/files/a.pdf"), Err(ChannelError::Later("Slack (file): no connection".into(), None)));
    }

    #[test]
    fn a_file_goes_out_where_slack_says_and_nowhere_else() {
        let stand = Stand::start();
        let slack = stand.slack();
        let file = OutgoingAttachment { name: "../re\"port.txt".into(), mime_type: Some("text/plain".into()), bytes: b"line one\nline two".to_vec() };
        stand.says("files.getUploadURLExternal", json!({"ok": true, "upload_url": format!("{}/upload/v1/abc", stand.address), "file_id": "F9"}));
        let message = OutgoingMessage { attachments: vec![file.clone()], ..Default::default() };
        assert_eq!(slack.send_message(&place(Some("10.1")), &message).unwrap(), "");
        let asked = stand.asked("/api/files.getUploadURLExternal");
        assert_eq!(asked[0].form(), [("filename".to_owned(), "report.txt".to_owned()), ("length".to_owned(), "17".to_owned())].into());
        let put = stand.asked("/upload/v1/abc");
        // The address is the ticket: the token does not go with the bytes.
        assert_eq!((&put[0].body[..], &put[0].kind[..], &put[0].token[..]), (&b"line one\nline two"[..], "text/plain", ""));
        let done = stand.asked("/api/files.completeUploadExternal")[0].json();
        assert_eq!(done, json!({"files": [{"id": "F9", "title": "report.txt"}], "channel_id": "C1", "thread_ts": "10.1"}));

        // An address that is not this machine's (with the real Slack: not Slack's) gets nothing.
        stand.says("files.getUploadURLExternal", json!({"ok": true, "upload_url": "https://example.com/upload", "file_id": "F9"}));
        let error = slack.send_message(&place(None), &message).unwrap_err();
        assert_eq!(error, ChannelError::Refused("Slack (files.getUploadURLExternal): an address that is not Slack's".into()));
        assert_eq!(stand.asked("/api/files.completeUploadExternal").len(), 1);
        assert_eq!(slack.capabilities(), Capabilities { threads: true, attachments: true, reactions: true, edits: true, backfill: true, cards: true });
    }

    #[test]
    fn names_of_files_are_names_and_times_are_told_apart() {
        for (given, name) in [("a.pdf", "a.pdf"), ("../../etc/passwd", "passwd"), ("C:\\Users\\x\\a.txt", "a.txt"), ("a\r\nb\".txt", "ab.txt"), ("..", "file"), ("", "file"), ("dir/", "file")] {
            assert_eq!(file_name(given), name, "{given}");
        }
        assert_eq!(ts_ms_exact("1700000000.000100"), Some(1_700_000_000_000_100));
        assert_eq!(ts_ms_exact("1700000000"), Some(1_700_000_000_000_000));
        assert!(ts_ms_exact("1700000000.000200") > ts_ms_exact("1700000000.000100"));
        assert_eq!((ts_ms_exact("soon"), ts_ms_exact("1.x")), (None, None));
    }
}
