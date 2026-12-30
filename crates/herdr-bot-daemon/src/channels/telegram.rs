//! Telegram, by the Bot API's long polling: the daemon asks `getUpdates` for
//! what is new and Telegram answers when there is something, so it needs no
//! address others can reach.
//!
//! One token, the bot's, as BotFather gives it out. It is a part of every
//! address that is asked, so no error here quotes an address, and each goes
//! through `Secrets::hide`. Telegram keeps what was not fetched for a day and
//! hands it over on the next `getUpdates`, so nothing needs to be caught up
//! by another way.
//!
//! A bot sees a group's messages only if its privacy mode is off or it is an
//! admin there; it sees reactions only as an admin.

use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use super::secrets::Secrets;
use super::slack::{file_name, limited, split_by};
use super::{
    Adapter, Capabilities, ChannelError, Incoming, IncomingAttachment, MessageKind,
    OutgoingAttachment, OutgoingMessage, Place, Sink, Token, card_lines,
};

pub const TOKENS: [Token; 1] = [Token {
    name: "bot",
    variable: "HERDR_TELEGRAM_BOT_TOKEN",
    prefix: "",
}];

const API: &str = "https://api.telegram.org";
/// For tests against a stand-in on this machine. Never another host: it gets the token.
const API_VARIABLE: &str = "HERDR_TELEGRAM_API";

/// Telegram takes 4,096 characters, counted after its markup is read.
const MAX_CHARS: usize = 3_800;
/// With the line that says there is more, 6 messages at most.
const MAX_PARTS: usize = 5;
/// How long Telegram holds a `getUpdates` open. `stop` is noticed after at most this.
const POLL_S: u64 = 20;
/// With a stand-in, so that tests end soon.
const POLL_LOCAL_S: u64 = 1;
const PATIENCE: Duration = Duration::from_secs(20);
/// A file takes longer than a call.
const FILE_PATIENCE: Duration = Duration::from_secs(120);
/// What the Bot API hands out of a file at most.
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// What it takes of one.
const MAX_SEND_BYTES: usize = 50 * 1024 * 1024;
/// Messages that are known to be answered as answers, and not as topics.
const MAX_REPLIES_KNOWN: usize = 4_096;
const UPDATES: [&str; 3] = ["message", "edited_message", "message_reaction"];

/// What the adapter can do, also while nothing is connected. Nothing is
/// caught up by another way: Telegram hands over what was not fetched.
pub const CAPABILITIES: Capabilities = Capabilities {
    threads: true,
    attachments: true,
    reactions: true,
    edits: true,
    backfill: false,
    cards: true,
};

pub struct Telegram {
    api: String,
    http: reqwest::blocking::Client,
    secrets: Secrets,
    /// The update to ask for next. Asking for it tells Telegram that all before it arrived.
    offset: Mutex<Option<i64>>,
    /// Threads (`chat:thread`) that are answers to a message and not topics of a forum.
    replies: Mutex<HashSet<String>>,
}

pub fn api() -> io::Result<String> {
    api_from(std::env::var(API_VARIABLE).ok())
}

fn api_from(given: Option<String>) -> io::Result<String> {
    let Some(given) = given.filter(|url| !url.is_empty()) else {
        return Ok(API.into());
    };
    let host = given
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .and_then(|host| host.rsplit_once(':'));
    match host {
        Some(("127.0.0.1" | "localhost", port)) if port.parse::<u16>().is_ok() => {
            Ok(given.trim_end_matches('/').into())
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{API_VARIABLE} is for tests: only http://127.0.0.1:<port>"),
        )),
    }
}

/// What a call came to, when it did not work.
struct Failed {
    /// Telegram's own number for it, if it answered.
    code: Option<u64>,
    /// Its words, in small letters.
    description: String,
    error: ChannelError,
}

/// The bot itself.
struct Me {
    id: String,
    /// Without the `@`.
    username: String,
}

impl Telegram {
    pub fn new(secrets: Secrets, api: String) -> io::Result<Self> {
        let mut http = reqwest::blocking::Client::builder()
            // Longer than a `getUpdates` is held open.
            .timeout(Duration::from_secs(POLL_S + 15))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("nightherd-botd/", env!("CARGO_PKG_VERSION")));
        if api != API {
            http = http.no_proxy();
        }
        let http = http.build().map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self {
            api,
            http,
            secrets,
            offset: Mutex::default(),
            replies: Mutex::default(),
        })
    }

    /// Asks Telegram whose token this is: the bot's id, and its name with the `@`.
    pub fn verify(&self) -> Result<(String, String), ChannelError> {
        self.me().map(|me| (me.id, format!("@{}", me.username)))
    }

    fn me(&self) -> Result<Me, ChannelError> {
        let me = self.read("getMe", &json!({}), PATIENCE)?;
        let id = me["id"].as_i64().ok_or_else(|| {
            ChannelError::Later(
                "Telegram (getMe): an answer without the bot's id".into(),
                None,
            )
        })?;
        Ok(Me {
            id: id.to_string(),
            username: me["username"].as_str().unwrap_or_default().to_owned(),
        })
    }

    fn poll_s(&self) -> u64 {
        if self.api == API {
            POLL_S
        } else {
            POLL_LOCAL_S
        }
    }

    /// The address of a method. The token is in it, so it is never shown.
    fn address(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api, self.secrets.get("bot"))
    }

    /// The text of an error, with nothing of the token in it.
    fn say(&self, method: &str, error: &dyn std::fmt::Display) -> String {
        self.secrets.hide(&format!("Telegram ({method}): {error}"))
    }

    /// One call of the Bot API with a JSON body. Returns its `result`.
    fn call(&self, method: &str, body: &Value, patience: Duration) -> Result<Value, Failed> {
        let request = self.http.post(self.address(method)).timeout(patience);
        self.finish(
            method,
            request
                .header("Content-Type", "application/json; charset=utf-8")
                .body(body.to_string()),
        )
    }

    fn finish(
        &self,
        method: &str,
        request: reqwest::blocking::RequestBuilder,
    ) -> Result<Value, Failed> {
        let failed = |code: Option<u64>, description: &str, error: ChannelError| Failed {
            code,
            description: description.to_lowercase(),
            error,
        };
        // What `reqwest` says of an error has the address in it, and so the token: none of it is passed on.
        let answer = request.send().map_err(|e| match e.is_connect() {
            true => failed(
                None,
                "",
                ChannelError::Later(self.say(method, &"no connection"), None),
            ),
            // It may have gone through.
            false => failed(
                None,
                "",
                ChannelError::Unsure(self.say(
                    method,
                    &if e.is_timeout() {
                        "no answer in time"
                    } else {
                        "the connection broke"
                    },
                )),
            ),
        })?;
        let status = answer.status();
        let text = answer.text().map_err(|_| {
            failed(
                None,
                "",
                ChannelError::Unsure(self.say(method, &"the connection broke")),
            )
        })?;
        let Ok(answer) = serde_json::from_str::<Value>(&text) else {
            let what = if status.is_success() {
                "an answer that is not JSON".to_owned()
            } else {
                status.to_string()
            };
            return Err(failed(
                Some(u64::from(status.as_u16())),
                "",
                ChannelError::Unsure(self.say(method, &what)),
            ));
        };
        if answer["ok"] == true {
            return Ok(answer["result"].clone());
        }
        let code = answer["error_code"]
            .as_u64()
            .unwrap_or_else(|| u64::from(status.as_u16()));
        let description = answer["description"].as_str().unwrap_or("unknown error");
        let error = match code {
            429 => {
                let wait = answer["parameters"]["retry_after"]
                    .as_u64()
                    .unwrap_or(30)
                    .min(3600);
                ChannelError::Later(self.say(method, &"too many messages"), Some(wait * 1000))
            }
            // Telegram answers 404 to a token it does not know.
            401 | 404 => ChannelError::Refused(self.say(
                method,
                &format!("{description}. Run channel connect again with a new token"),
            )),
            403 => ChannelError::Refused(self.say(
                method,
                &format!("{description}. Add the bot to the chat, or write to it first"),
            )),
            // Somebody else asks with the same token; one of the two gives way.
            409 => ChannelError::Later(self.say(method, &description), None),
            500.. => ChannelError::Unsure(self.say(method, &description)),
            _ => ChannelError::Refused(self.say(method, &description)),
        };
        Err(failed(Some(code), description, error))
    }

    /// A call that changes nothing: nothing is lost by asking again.
    fn read(&self, method: &str, body: &Value, patience: Duration) -> Result<Value, ChannelError> {
        self.call(method, body, patience)
            .map_err(|failed| match failed.error {
                ChannelError::Unsure(error) => ChannelError::Later(error, None),
                other => other,
            })
    }

    /// Sends something to a place. In a thread, as a message of that topic;
    /// where Telegram knows no such topic, as an answer to that message.
    /// `send` gets the field that says which, if any.
    fn deliver(
        &self,
        to: &Place,
        send: impl Fn(Option<(&'static str, i64)>) -> Result<Value, Failed>,
    ) -> Result<Value, Failed> {
        let Some(thread) = &to.thread else {
            return send(None);
        };
        let Ok(number) = thread.parse::<i64>() else {
            let error = ChannelError::Refused(format!(
                "Telegram: {thread:?} is no thread; it is the number of a topic or of a message"
            ));
            return Err(Failed {
                code: None,
                description: String::new(),
                error,
            });
        };
        let key = format!("{}:{thread}", to.channel);
        if !self.replies.lock().unwrap().contains(&key) {
            match send(Some(("message_thread_id", number))) {
                // Nothing was posted, so the other way is safe to try.
                Err(failed)
                    if failed.code == Some(400)
                        && failed.description.contains("thread not found") => {}
                other => return other,
            }
            self.replies.lock().unwrap().insert(key);
        }
        send(Some(("reply_to_message_id", number)))
    }

    /// One message of text (Markdown), with buttons under it if there are
    /// some. If Telegram cannot read what the markup became, the text goes as it is.
    fn post(
        &self,
        to: &Place,
        text: &str,
        buttons: Option<&Value>,
    ) -> Result<String, ChannelError> {
        let body = |rich: bool, thread: Option<(&'static str, i64)>| {
            let mut body = json!({
                "chat_id": chat_id(&to.channel),
                "text": if rich { html(text) } else { text.to_owned() },
                // A preview would make Telegram fetch an address that the bot wrote.
                "link_preview_options": { "is_disabled": true },
            });
            if rich {
                body["parse_mode"] = json!("HTML");
                if let Some(buttons) = buttons {
                    body["reply_markup"] = json!({ "inline_keyboard": buttons });
                }
            }
            in_thread(&mut body, thread);
            body
        };
        let posted = match self.deliver(to, |thread| {
            self.call("sendMessage", &body(true, thread), PATIENCE)
        }) {
            // Refused as it was written, so nothing was posted.
            Err(failed)
                if failed.code == Some(400)
                    && ["parse", "entit", "button"]
                        .iter()
                        .any(|word| failed.description.contains(word)) =>
            {
                self.deliver(to, |thread| {
                    self.call("sendMessage", &body(false, thread), PATIENCE)
                })
            }
            other => other,
        };
        posted
            .map(|message| {
                message["message_id"]
                    .as_i64()
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            })
            .map_err(|failed| failed.error)
    }

    /// One file, as a document.
    fn upload(&self, to: &Place, file: &OutgoingAttachment) -> Result<String, ChannelError> {
        let name = file_name(&file.name);
        if file.bytes.len() > MAX_SEND_BYTES {
            return Err(ChannelError::Refused(format!(
                "Telegram: {name} is too large to send (50 MB at most)"
            )));
        }
        let posted = self.deliver(to, |thread| {
            let mut fields = vec![("chat_id", to.channel.clone())];
            if let Some((key, number)) = thread {
                fields.push((key, number.to_string()));
                if key == "reply_to_message_id" {
                    fields.push(("allow_sending_without_reply", "true".into()));
                }
            }
            let (boundary, body) = multipart(&fields, &name, file);
            let kind = format!("multipart/form-data; boundary={boundary}");
            self.finish(
                "sendDocument",
                self.http
                    .post(self.address("sendDocument"))
                    .timeout(FILE_PATIENCE)
                    .header("Content-Type", kind)
                    .body(body),
            )
        });
        posted
            .map(|message| {
                message["message_id"]
                    .as_i64()
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            })
            .map_err(|failed| failed.error)
    }

    /// What somebody wrote or did to a message, if the update is that.
    fn incoming(&self, update: &Value, me: &Me) -> Option<Incoming> {
        if update["message_reaction"].is_object() {
            return reaction(&update["message_reaction"], me);
        }
        let (message, edited) = match (&update["message"], &update["edited_message"]) {
            (message, _) if message.is_object() => (message, false),
            (_, message) if message.is_object() => (message, true),
            _ => return None,
        };
        let mut found = written(message, me, edited)?;
        // A message that is in no thread is answered as an answer to it, so
        // that the answer stands with what it answers.
        if found.place.thread.is_none() {
            found.reply_to.thread = found.external_id.clone();
        }
        // A thread that is no topic is answered as an answer to its message.
        if let (Some(thread), false) = (&found.reply_to.thread, message["message_thread_id"].is_i64())
        {
            let mut replies = self.replies.lock().unwrap();
            // Not kept for good: one that is forgotten is found out again
            // when it is answered (see `threaded`).
            if replies.len() >= MAX_REPLIES_KNOWN {
                replies.clear();
            }
            replies.insert(format!("{}:{thread}", found.reply_to.channel));
        }
        Some(found)
    }
}

impl Adapter for Telegram {
    /// Asks for what is new until `stop` is set, which is noticed when
    /// Telegram answers: after 20 seconds at most.
    fn listen(&self, stop: &AtomicBool, sink: &dyn Sink) -> Result<(), ChannelError> {
        let me = self.me()?;
        sink.up();
        let ask = |timeout: u64, limit: u64| {
            let mut body =
                json!({ "timeout": timeout, "limit": limit, "allowed_updates": UPDATES });
            if let Some(offset) = *self.offset.lock().unwrap() {
                body["offset"] = json!(offset);
            }
            self.read("getUpdates", &body, Duration::from_secs(timeout + 15))
        };
        'asking: while !stop.load(Ordering::Relaxed) {
            let updates = ask(self.poll_s(), 100)?;
            for update in updates.as_array().into_iter().flatten() {
                let Some(id) = update["update_id"].as_i64() else {
                    continue;
                };
                if let Some(Err(e)) = self.incoming(update, &me).map(|message| sink.take(message)) {
                    // Not asked past it, so it comes again.
                    eprintln!("nightherd-botd: cannot take a message from Telegram now: {e}");
                    for _ in 0..10 {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    continue 'asking;
                }
                *self.offset.lock().unwrap() = Some(id + 1);
            }
        }
        // So that what was taken last does not come again to whoever listens next.
        if self.offset.lock().unwrap().is_some() {
            let _ = ask(0, 1);
        }
        Ok(())
    }

    fn split(&self, text: &str) -> Vec<String> {
        split_by(text, MAX_CHARS, MAX_PARTS)
    }

    fn send(&self, to: &Place, text: &str) -> Result<(), ChannelError> {
        self.post(to, text, None).map(drop)
    }

    /// The file's bytes by the `file_id` that came with a message.
    fn fetch_file(
        &self,
        file_ref: &str,
    ) -> Result<(Vec<u8>, String, Option<String>), ChannelError> {
        let refused = |what: &str| ChannelError::Refused(format!("Telegram (file): {what}"));
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if file_ref.is_empty() || file_ref.len() > 300 || !file_ref.chars().all(plain) {
            return Err(refused("that is no file of a message"));
        }
        let file = self.read("getFile", &json!({ "file_id": file_ref }), PATIENCE)?;
        if file["file_size"]
            .as_u64()
            .is_some_and(|size| size > MAX_FILE_BYTES)
        {
            return Err(refused("it is larger than 20 MB"));
        }
        // It becomes a part of an address, so it may be nothing but a path below the bot's files.
        let path = file["file_path"].as_str().unwrap_or_default();
        let part = |part: &str| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-+ ()".contains(c))
        };
        if path.is_empty() || path.len() > 500 || !path.split('/').all(part) {
            return Err(refused("Telegram gave no path to it"));
        }
        let later = |what: &str| ChannelError::Later(format!("Telegram (file): {what}"), None);
        let url = format!(
            "{}/file/bot{}/{}",
            self.api,
            self.secrets.get("bot"),
            path.replace(' ', "%20")
        );
        let answer = self.http.get(url).timeout(FILE_PATIENCE).send();
        let answer = answer.map_err(|e| {
            later(if e.is_timeout() {
                "no answer in time"
            } else {
                "no connection"
            })
        })?;
        let status = answer.status();
        if !status.is_success() {
            let say = self.say("file", &status);
            return Err(if status.is_server_error() || status.as_u16() == 429 {
                ChannelError::Later(say, None)
            } else {
                ChannelError::Refused(say)
            });
        }
        let kind = answer
            .headers()
            .get("Content-Type")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_owned());
        let bytes = limited(answer, MAX_FILE_BYTES).map_err(|e| match e {
            Some(_) => later("the connection broke"),
            None => refused("it is larger than 20 MB"),
        })?;
        let name = file_name(path);
        // Telegram says the same of every file, which tells nothing.
        Ok((
            bytes,
            name,
            kind.filter(|kind| !kind.is_empty() && kind != "application/octet-stream"),
        ))
    }

    /// The text with the card below it, in pieces, then the files. Links of
    /// the card are buttons under the last piece. Once a piece is posted, a
    /// failure of what follows is `Unsure`: sending the whole again would
    /// post that piece twice.
    fn send_message(&self, to: &Place, message: &OutgoingMessage) -> Result<String, ChannelError> {
        let card = message
            .card
            .as_ref()
            .map(card_markdown)
            .filter(|card| !card.is_empty());
        let text = [message.text.trim(), card.as_deref().unwrap_or_default()]
            .iter()
            .filter(|text| !text.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n\n");
        let buttons = message.card.as_ref().and_then(buttons);
        let mut posted: Option<String> = None;
        let after = |posted: &Option<String>, e: ChannelError| match (posted, e) {
            (Some(_), ChannelError::Later(error, _) | ChannelError::Refused(error)) => {
                ChannelError::Unsure(format!("{error}; a part of it was posted"))
            }
            (_, e) => e,
        };
        let parts = self.split(&text);
        for (i, part) in parts.iter().enumerate() {
            let buttons = buttons.as_ref().filter(|_| i + 1 == parts.len());
            posted = Some(
                self.post(to, part, buttons)
                    .map_err(|e| after(&posted, e))?,
            );
        }
        for file in &message.attachments {
            posted = Some(self.upload(to, file).map_err(|e| after(&posted, e))?);
        }
        posted.ok_or_else(|| ChannelError::Refused("Telegram: there is nothing to send".into()))
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }
}

/// A chat is a number, or the `@name` of a public one.
fn chat_id(channel: &str) -> Value {
    channel
        .parse::<i64>()
        .map_or_else(|_| json!(channel), |number| json!(number))
}

fn in_thread(body: &mut Value, thread: Option<(&'static str, i64)>) {
    let Some((key, number)) = thread else { return };
    body[key] = json!(number);
    if key == "reply_to_message_id" {
        // If that message is gone, the answer still goes to the chat.
        body["allow_sending_without_reply"] = json!(true);
    }
}

/// A message, new or changed, as it comes in. What bots and channels
/// themselves write is not.
fn written(message: &Value, me: &Me, edited: bool) -> Option<Incoming> {
    let number = |value: &Value| value.as_i64().map(|number| number.to_string());
    let (chat, from, id) = (
        number(&message["chat"]["id"])?,
        number(&message["from"]["id"])?,
        number(&message["message_id"])?,
    );
    if message["from"]["is_bot"] == true || from == me.id {
        return None;
    }
    let direct = message["chat"]["type"] == "private";
    let thread = number(&message["message_thread_id"])
        .or_else(|| number(&message["reply_to_message"]["message_id"]));
    let said = message["text"]
        .as_str()
        .or_else(|| message["caption"].as_str())
        .unwrap_or_default();
    let (text, named) = without_mention(said, &me.username);
    let place = Place {
        channel: chat.clone(),
        thread,
    };
    let date = |key: &str| {
        message[key]
            .as_u64()
            .map(|seconds| seconds.saturating_mul(1000))
    };
    let changed = message["edit_date"].as_u64().unwrap_or_default();
    Some(Incoming {
        id: if edited {
            format!("{chat}:{id}:edit:{changed}")
        } else {
            format!("{chat}:{id}")
        },
        reply_to: place.clone(),
        place,
        from,
        text,
        direct,
        mentions_us: direct || named,
        kind: if edited {
            MessageKind::Edit
        } else {
            MessageKind::Message
        },
        external_id: Some(id.clone()),
        target_id: edited.then_some(id.clone()),
        reaction: None,
        attachments: files(message, &id),
        at_ms: if edited {
            date("edit_date").or_else(|| date("date"))
        } else {
            date("date")
        },
    })
}

/// The text without the bot's `@name`, and whether it was there.
fn without_mention(text: &str, username: &str) -> (String, bool) {
    if username.is_empty() {
        return (text.trim().to_owned(), false);
    }
    let name = format!("@{}", username.to_lowercase());
    // Names are ASCII, so small letters keep every place in the text where it was.
    let lower = text.to_ascii_lowercase();
    let (mut out, mut at, mut found) = (String::new(), 0, false);
    while let Some(start) = lower[at..].find(&name).map(|start| start + at) {
        let end = start + name.len();
        // `@herdr_bot2` is somebody else.
        let goes_on = lower[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        out.push_str(&text[at..if goes_on { end } else { start }]);
        found |= !goes_on;
        at = end;
    }
    out.push_str(&text[at..]);
    (out.trim().to_owned(), found)
}

/// The files of a message: a document, the largest size of a photo, audio,
/// video and a voice message. `url` is the `file_id` that `fetch_file` takes.
fn files(message: &Value, message_id: &str) -> Vec<IncomingAttachment> {
    let text = |file: &Value, key: &str| {
        file[key]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let one = |file: &Value, name: String, kind: Option<&str>| {
        let url = text(file, "file_id")?;
        Some(IncomingAttachment {
            id: text(file, "file_unique_id").unwrap_or_else(|| url.clone()),
            name: file_name(&text(file, "file_name").unwrap_or(name)),
            mime_type: text(file, "mime_type").or_else(|| kind.map(str::to_owned)),
            size_bytes: file["file_size"].as_u64(),
            url,
        })
    };
    let area =
        |size: &&Value| size["width"].as_u64().unwrap_or(0) * size["height"].as_u64().unwrap_or(0);
    let photo = message["photo"]
        .as_array()
        .and_then(|sizes| sizes.iter().max_by_key(area));
    let mut found = Vec::new();
    found.extend(one(
        &message["document"],
        format!("document-{message_id}"),
        None,
    ));
    found.extend(
        photo.and_then(|photo| one(photo, format!("photo-{message_id}.jpg"), Some("image/jpeg"))),
    );
    found.extend(one(&message["audio"], format!("audio-{message_id}"), None));
    found.extend(one(
        &message["video"],
        format!("video-{message_id}.mp4"),
        Some("video/mp4"),
    ));
    found.extend(one(
        &message["voice"],
        format!("voice-{message_id}.ogg"),
        Some("audio/ogg"),
    ));
    found
}

/// An emoji that somebody put on a message. One that was taken off is nothing.
fn reaction(event: &Value, me: &Me) -> Option<Incoming> {
    let number = |value: &Value| value.as_i64().map(|number| number.to_string());
    let (chat, from, id) = (
        number(&event["chat"]["id"])?,
        number(&event["user"]["id"])?,
        number(&event["message_id"])?,
    );
    if event["user"]["is_bot"] == true || from == me.id {
        return None;
    }
    let emoji = |reaction: &Value| match reaction["type"].as_str() {
        Some("emoji") => reaction["emoji"].as_str().map(str::to_owned),
        Some("custom_emoji") => reaction["custom_emoji_id"]
            .as_str()
            .map(|id| format!("custom:{id}")),
        _ => None,
    };
    let all = |key: &str| {
        event[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(emoji)
            .collect::<Vec<_>>()
    };
    let before = all("old_reaction");
    let new = all("new_reaction")
        .into_iter()
        .find(|emoji| !before.contains(emoji))?;
    let date = event["date"].as_u64().unwrap_or_default();
    let place = Place {
        channel: chat.clone(),
        thread: None,
    };
    Some(Incoming {
        id: format!("{chat}:{id}:reaction:{from}:{date}"),
        reply_to: place.clone(),
        place,
        from,
        direct: event["chat"]["type"] == "private",
        kind: MessageKind::Reaction,
        target_id: Some(id),
        reaction: Some(new),
        at_ms: event["date"]
            .as_u64()
            .map(|seconds| seconds.saturating_mul(1000)),
        ..Default::default()
    })
}

/// A card as Markdown: what it is called in bold, then what it says. Its
/// links that become buttons are left out of the text.
fn card_markdown(card: &Value) -> String {
    let (title, lines) = card_lines(card);
    let has_buttons = buttons(card).is_some();
    let lines = lines
        .into_iter()
        .filter(|line| !(has_buttons && line.starts_with('[') && line.contains("]: http")));
    title
        .map(|title| format!("**{}**", title.replace("**", "")))
        .into_iter()
        .chain(lines)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The card's actions that lead somewhere, as buttons, each in a row of its own.
fn buttons(card: &Value) -> Option<Value> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let one = |action: &Value| {
        let label = ["label", "title", "text"]
            .iter()
            .find_map(|key| text(&action[*key]))?;
        let url = text(&action["url"])
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"))?;
        Some(json!([{ "text": label.chars().take(60).collect::<String>(), "url": url }]))
    };
    let rows: Vec<Value> = card["actions"]
        .as_array()?
        .iter()
        .filter_map(one)
        .take(8)
        .collect();
    (!rows.is_empty()).then(|| json!(rows))
}

static BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*(\S(?:[^*\n]*\S)?)\*\*").unwrap());
static HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#{1,6} +(.+?)\s*#*$").unwrap());
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\[\]\n]+)\]\(([^()\s]+)\)").unwrap());

/// Markdown as the HTML that Telegram reads: bold, code and code blocks.
/// Everything is escaped first, so a text cannot bring markup of its own, and
/// a link shows its address beside its label instead of hiding it.
fn html(text: &str) -> String {
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let mut out = String::with_capacity(text.len());
    // Every second piece is code: between fences, and in them between single marks.
    let blocks: Vec<&str> = text.split("```").collect();
    for (i, block) in blocks.iter().enumerate() {
        // A fence that nothing closes is no fence.
        let closed = i + 1 < blocks.len();
        if i % 2 == 1 && closed {
            // Without the line that names the language.
            let code = block
                .split_once('\n')
                .filter(|(first, _)| !first.contains(' '))
                .map_or(*block, |(_, code)| code);
            out.push_str(&format!("<pre>{code}</pre>"));
            continue;
        }
        if i % 2 == 1 {
            out.push_str("```");
        }
        let pieces: Vec<&str> = block.split('`').collect();
        for (i, piece) in pieces.iter().enumerate() {
            if i % 2 == 1 && i + 1 < pieces.len() {
                out.push_str(&format!("<code>{piece}</code>"));
                continue;
            }
            if i % 2 == 1 {
                out.push('`');
            }
            let piece = HEADING.replace_all(piece, |found: &regex::Captures| {
                format!("**{}**", found[1].replace("**", ""))
            });
            let piece = LINK.replace_all(&piece, |found: &regex::Captures| {
                match found[1] == found[2] {
                    true => found[1].to_owned(),
                    false => format!("{} ({})", &found[1], &found[2]),
                }
            });
            out.push_str(&BOLD.replace_all(&piece, "<b>$1</b>"));
        }
    }
    out
}

/// The body of a `multipart/form-data` request with the fields and one file,
/// and the line that parts them.
fn multipart(
    fields: &[(&str, String)],
    name: &str,
    file: &OutgoingAttachment,
) -> (String, Vec<u8>) {
    // One that is nowhere in the file.
    let boundary = loop {
        let random = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let boundary = format!("nightherd-{random:016x}");
        if !file
            .bytes
            .windows(boundary.len())
            .any(|window| window == boundary.as_bytes())
        {
            break boundary;
        }
    };
    let mut body = Vec::with_capacity(file.bytes.len() + 1024);
    for (key, value) in fields {
        body.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    let kind = file
        .mime_type
        .as_deref()
        .filter(|kind| kind.chars().all(|c| c.is_ascii_graphic()))
        .unwrap_or("application/octet-stream");
    // `file_name` left no quote or line end in it.
    let head = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{name}\"\r\nContent-Type: {kind}\r\n\r\n"
    );
    body.extend(head.as_bytes());
    body.extend(&file.bytes);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    const TOKEN: &str = "123456:AAH-made_up-token";

    fn secrets() -> Secrets {
        Secrets::new(
            super::super::Messenger::Telegram,
            [("bot".to_owned(), TOKEN.to_owned())].into(),
        )
        .unwrap()
    }

    /// One request as the stand-in got it.
    #[derive(Clone, Debug)]
    struct Request {
        /// Without the token: `getMe`, or `file/<path>`.
        method: String,
        kind: String,
        body: Vec<u8>,
    }

    impl Request {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    /// Status and body.
    type Answer = (u16, Vec<u8>);

    /// A stand-in for the Bot API on this machine. What a method answers is
    /// taken from its queue; without one, `getUpdates` has nothing new,
    /// `getMe` is the bot and the rest posts message 900.
    struct Stand {
        api: String,
        requests: Arc<Mutex<Vec<Request>>>,
        answers: Arc<Mutex<BTreeMap<String, VecDeque<Answer>>>>,
    }

    fn fine(result: Value) -> Answer {
        (
            200,
            json!({ "ok": true, "result": result })
                .to_string()
                .into_bytes(),
        )
    }

    fn failing(code: u16, description: &str) -> Answer {
        (
            code,
            json!({ "ok": false, "error_code": code, "description": description })
                .to_string()
                .into_bytes(),
        )
    }

    impl Stand {
        fn start() -> Self {
            let web = TcpListener::bind("127.0.0.1:0").unwrap();
            let stand = Self {
                api: format!("http://{}", web.local_addr().unwrap()),
                requests: Arc::default(),
                answers: Arc::default(),
            };
            let (requests, answers) = (stand.requests.clone(), stand.answers.clone());
            std::thread::spawn(move || {
                for stream in web.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let Some((path, kind, body)) = read_request(&stream) else {
                        continue;
                    };
                    // Only who has the token is answered.
                    let method = path
                        .strip_prefix(&format!("/bot{TOKEN}/"))
                        .map(str::to_owned);
                    let method = method.or_else(|| {
                        path.strip_prefix(&format!("/file/bot{TOKEN}/"))
                            .map(|path| format!("file/{path}"))
                    });
                    let Some(method) = method else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        continue;
                    };
                    let queued = answers
                        .lock()
                        .unwrap()
                        .get_mut(&method)
                        .and_then(VecDeque::pop_front);
                    let (status, answer) = queued.unwrap_or_else(|| match &method[..] {
                        "getMe" => {
                            fine(json!({ "id": 123456, "is_bot": true, "username": "Herdr_Bot" }))
                        }
                        "getUpdates" => {
                            std::thread::sleep(Duration::from_millis(30));
                            fine(json!([]))
                        }
                        _ => fine(json!({ "message_id": 900 })),
                    });
                    let asked = Request {
                        method: method.clone(),
                        kind,
                        body,
                    };
                    requests.lock().unwrap().push(asked);
                    let kind = if method.starts_with("file/") {
                        "application/octet-stream"
                    } else {
                        "application/json"
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: {kind}\r\nConnection: close\r\n\r\n",
                        answer.len()
                    );
                    let _ = stream
                        .write_all(head.as_bytes())
                        .and_then(|()| stream.write_all(&answer));
                }
            });
            stand
        }

        fn telegram(&self) -> Telegram {
            Telegram::new(secrets(), self.api.clone()).unwrap()
        }

        fn answer(&self, method: &str, answer: Answer) {
            self.answers
                .lock()
                .unwrap()
                .entry(method.to_owned())
                .or_default()
                .push_back(answer);
        }

        fn asked(&self, method: &str) -> Vec<Request> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.method == method)
                .cloned()
                .collect()
        }
    }

    fn read_request(mut stream: &TcpStream) -> Option<(String, String, Vec<u8>)> {
        let (mut bytes, mut buffer) = (Vec::new(), [0; 8192]);
        loop {
            let n = stream.read(&mut buffer).ok().filter(|n| *n > 0)?;
            bytes.extend(&buffer[..n]);
            let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
            let header = |name: &str| {
                head.lines().find_map(|line| {
                    line.split_once(": ")
                        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.to_owned())
                })
            };
            let length: usize = header("content-length")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            if bytes.len() < end + 4 + length {
                continue;
            }
            let path = head.split(' ').nth(1)?.to_owned();
            return Some((
                path,
                header("content-type").unwrap_or_default(),
                bytes[end + 4..end + 4 + length].to_vec(),
            ));
        }
    }

    /// Keeps what comes in, and ends the listening after so many.
    struct Taken {
        messages: Mutex<Vec<Incoming>>,
        up: AtomicBool,
        stop: AtomicBool,
        enough: usize,
        /// The first so many are not taken.
        refuse: Mutex<usize>,
    }

    impl Taken {
        fn after(enough: usize) -> Self {
            Self {
                messages: Mutex::default(),
                up: AtomicBool::new(false),
                stop: AtomicBool::new(false),
                enough,
                refuse: Mutex::new(0),
            }
        }
    }

    impl Sink for Taken {
        fn up(&self) {
            self.up.store(true, Ordering::Relaxed);
        }

        fn take(&self, message: Incoming) -> io::Result<()> {
            let mut refuse = self.refuse.lock().unwrap();
            if *refuse > 0 {
                *refuse -= 1;
                return Err(io::Error::other("not now"));
            }
            let mut messages = self.messages.lock().unwrap();
            messages.push(message);
            self.stop
                .store(messages.len() >= self.enough, Ordering::Relaxed);
            Ok(())
        }
    }

    fn place(channel: &str, thread: Option<&str>) -> Place {
        Place {
            channel: channel.into(),
            thread: thread.map(str::to_owned),
        }
    }

    fn me() -> Me {
        Me {
            id: "123456".into(),
            username: "Herdr_Bot".into(),
        }
    }

    fn message(more: Value) -> Value {
        let mut message = json!({
            "message_id": 41, "date": 1_700_000_000, "text": "hi",
            "from": { "id": 7, "is_bot": false, "first_name": "Ada" }, "chat": { "id": -100200, "type": "supergroup" },
        });
        message
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        message
    }

    #[test]
    fn the_stand_in_is_only_ever_on_this_machine() {
        assert_eq!(api_from(None).unwrap(), "https://api.telegram.org");
        assert_eq!(
            api_from(Some(String::new())).unwrap(),
            "https://api.telegram.org"
        );
        assert_eq!(
            api_from(Some("http://127.0.0.1:8081/".into())).unwrap(),
            "http://127.0.0.1:8081"
        );
        assert_eq!(
            api_from(Some("http://localhost:9".into())).unwrap(),
            "http://localhost:9"
        );
        for other in [
            "https://127.0.0.1:8081",
            "http://127.0.0.1",
            "http://example.com:80",
            "http://127.0.0.1.example.com:80",
            "http://127.0.0.1:80@example.com/",
            "http://localhost:80@example.com:80",
            "http://example.com/127.0.0.1:80",
            "http://127.0.0.1:80?@example.com",
            "http://[::1]:80",
            "127.0.0.1:80",
            "http://127.0.0.1:99999",
        ] {
            let error = api_from(Some(other.into())).unwrap_err().to_string();
            assert!(
                error.contains("HERDR_TELEGRAM_API is for tests"),
                "{other}: {error}"
            );
        }
    }

    #[test]
    fn the_token_says_whose_bot_it_is() {
        let stand = Stand::start();
        let telegram = stand.telegram();
        assert_eq!(
            telegram.verify().unwrap(),
            ("123456".to_owned(), "@Herdr_Bot".to_owned())
        );
        assert_eq!(stand.asked("getMe").len(), 1);
        assert_eq!(
            telegram.capabilities(),
            Capabilities {
                threads: true,
                attachments: true,
                reactions: true,
                edits: true,
                backfill: false,
                cards: true
            }
        );
    }

    #[test]
    fn no_error_shows_the_token() {
        let stand = Stand::start();
        let telegram = stand.telegram();
        // Even where the other side writes it out.
        stand.answer(
            "getMe",
            failing(401, &format!("Unauthorized: bot{TOKEN} is revoked")),
        );
        let refused = telegram.verify().unwrap_err();
        assert_eq!(refused, ChannelError::Refused("Telegram (getMe): Unauthorized: bot[token] is revoked. Run channel connect again with a new token".into()));
        stand.answer(
            "getMe",
            (
                502,
                format!("<html>bad gateway for /bot{TOKEN}/getMe</html>").into_bytes(),
            ),
        );
        stand.answer(
            "sendMessage",
            failing(429, "Too Many Requests: retry after 7"),
        );
        stand.answer(
            "sendMessage",
            failing(403, "Forbidden: bot was blocked by the user"),
        );
        stand.answer("sendMessage", failing(500, "Internal Server Error"));
        stand.answer(
            "getFile",
            failing(400, &format!("Bad Request: invalid file_id for {TOKEN}")),
        );
        let nobody = Telegram::new(secrets(), "http://127.0.0.1:1".into()).unwrap();
        let errors = [
            telegram.verify().unwrap_err(),
            telegram.send(&place("7", None), "hi").unwrap_err(),
            telegram.send(&place("7", None), "hi").unwrap_err(),
            telegram.send(&place("7", None), "hi").unwrap_err(),
            telegram.fetch_file("AgADBAAD").unwrap_err(),
            nobody.verify().unwrap_err(),
            nobody.send(&place("7", None), "hi").unwrap_err(),
            nobody.fetch_file("AgADBAAD").unwrap_err(),
            nobody
                .listen(&AtomicBool::new(false), &Taken::after(1))
                .unwrap_err(),
        ];
        assert_eq!(
            errors[0],
            ChannelError::Later("Telegram (getMe): 502 Bad Gateway".into(), None)
        );
        assert_eq!(
            errors[1],
            ChannelError::Later(
                "Telegram (sendMessage): too many messages".into(),
                Some(30_000)
            )
        );
        assert!(
            matches!(&errors[2], ChannelError::Refused(error) if error.contains("blocked by the user. Add the bot to the chat")),
            "{:?}",
            errors[2]
        );
        assert_eq!(
            errors[3],
            ChannelError::Unsure("Telegram (sendMessage): Internal Server Error".into())
        );
        assert_eq!(
            errors[4],
            ChannelError::Refused(
                "Telegram (getFile): Bad Request: invalid file_id for [token]".into()
            )
        );
        assert_eq!(
            errors[5],
            ChannelError::Later("Telegram (getMe): no connection".into(), None)
        );
        assert_eq!(
            errors[6],
            ChannelError::Later("Telegram (sendMessage): no connection".into(), None)
        );
        for error in &errors {
            let shown = format!("{error} {error:?}");
            assert!(
                !shown.contains(TOKEN)
                    && !shown.contains("AAH-made_up")
                    && !shown.contains("/bot1"),
                "{shown}"
            );
        }
        assert!(!format!("{:?}", secrets()).contains("AAH"));
    }

    #[test]
    fn telegram_says_how_long_to_wait() {
        let stand = Stand::start();
        let answer = json!({ "ok": false, "error_code": 429, "description": "Too Many Requests", "parameters": { "retry_after": 7 } });
        stand.answer("sendMessage", (429, answer.to_string().into_bytes()));
        let error = stand.telegram().send(&place("7", None), "hi").unwrap_err();
        assert_eq!(
            error,
            ChannelError::Later(
                "Telegram (sendMessage): too many messages".into(),
                Some(7_000)
            )
        );
    }

    #[test]
    fn what_people_write_comes_in_as_it_is_meant() {
        let telegram = Telegram::new(secrets(), "http://127.0.0.1:1".into()).unwrap();
        let read = |update: Value| telegram.incoming(&update, &me());
        let plain = read(json!({ "update_id": 1, "message": message(json!({})) })).unwrap();
        assert_eq!(
            (&plain.id[..], &plain.place, &plain.reply_to),
            (
                "-100200:41",
                &place("-100200", None),
                // Answered as an answer to it.
                &place("-100200", Some("41"))
            )
        );
        assert_eq!(
            (
                &plain.from[..],
                &plain.text[..],
                plain.direct,
                plain.mentions_us
            ),
            ("7", "hi", false, false)
        );
        assert_eq!(
            (
                plain.kind,
                plain.external_id.as_deref(),
                plain.target_id,
                plain.at_ms
            ),
            (
                MessageKind::Message,
                Some("41"),
                None,
                Some(1_700_000_000_000)
            )
        );

        // A topic of a forum, and an answer to a message, are threads.
        let topic = read(json!({ "message": message(json!({ "message_thread_id": 5, "is_topic_message": true, "reply_to_message": { "message_id": 30 } })) })).unwrap();
        assert_eq!(
            (&topic.place, &topic.reply_to),
            (&place("-100200", Some("5")), &place("-100200", Some("5")))
        );
        let answer = read(
            json!({ "message": message(json!({ "reply_to_message": { "message_id": 30 } })) }),
        )
        .unwrap();
        assert_eq!(answer.place, place("-100200", Some("30")));
        assert_eq!(
            *telegram.replies.lock().unwrap(),
            HashSet::from(["-100200:30".to_owned(), "-100200:41".to_owned()])
        );

        // Named, in any case of letters, or written to alone.
        let named = read(
            json!({ "message": message(json!({ "text": "@herdr_bot look at @Herdr_Bot2" })) }),
        )
        .unwrap();
        assert_eq!(
            (named.mentions_us, &named.text[..]),
            (true, "look at @Herdr_Bot2")
        );
        let other =
            read(json!({ "message": message(json!({ "text": "ask @Herdr_Bot2" })) })).unwrap();
        assert_eq!(
            (other.mentions_us, &other.text[..]),
            (false, "ask @Herdr_Bot2")
        );
        let private =
            read(json!({ "message": message(json!({ "chat": { "id": 7, "type": "private" } })) }))
                .unwrap();
        assert_eq!(
            (private.direct, private.mentions_us, &private.place),
            (true, true, &place("7", None))
        );

        let edited = read(json!({ "edited_message": message(json!({ "text": "hi!", "edit_date": 1_700_000_060 })) })).unwrap();
        assert_eq!(
            (edited.kind, edited.target_id.as_deref(), &edited.text[..]),
            (MessageKind::Edit, Some("41"), "hi!")
        );
        assert_eq!(
            (&edited.id[..], edited.at_ms),
            ("-100200:41:edit:1700000060", Some(1_700_000_060_000))
        );

        let reacted = json!({
            "chat": { "id": -100200, "type": "supergroup" }, "message_id": 41, "user": { "id": 7 }, "date": 1_700_000_090,
            "old_reaction": [{ "type": "emoji", "emoji": "👍" }], "new_reaction": [{ "type": "emoji", "emoji": "👍" }, { "type": "emoji", "emoji": "🔥" }],
        });
        let reaction = read(json!({ "message_reaction": reacted.clone() })).unwrap();
        assert_eq!(
            (
                reaction.kind,
                reaction.target_id.as_deref(),
                reaction.reaction.as_deref()
            ),
            (MessageKind::Reaction, Some("41"), Some("🔥"))
        );
        assert_eq!(
            (&reaction.from[..], &reaction.place, &reaction.text[..]),
            ("7", &place("-100200", None), "")
        );
        let mut taken_off = reacted;
        taken_off["new_reaction"] = json!([]);
        assert_eq!(read(json!({ "message_reaction": taken_off })), None);

        // Bots, this one included, channels' own posts and what is no message.
        for other in [
            json!({ "message": message(json!({ "from": { "id": 9, "is_bot": true } })) }),
            json!({ "message": message(json!({ "from": { "id": 123456 } })) }),
            json!({ "message": message(json!({ "from": null })) }),
            json!({ "channel_post": message(json!({})) }),
            json!({ "update_id": 3 }),
        ] {
            assert_eq!(read(other.clone()), None, "{other}");
        }
    }

    #[test]
    fn files_come_with_what_fetches_them() {
        let telegram = Telegram::new(secrets(), "http://127.0.0.1:1".into()).unwrap();
        let with = message(json!({
            "text": null, "caption": "the report",
            "document": { "file_id": "DOC1", "file_unique_id": "u1", "file_name": "../q3 report.pdf", "mime_type": "application/pdf", "file_size": 1234 },
            "photo": [
                { "file_id": "SMALL", "file_unique_id": "p1", "width": 90, "height": 60, "file_size": 100 },
                { "file_id": "LARGE", "file_unique_id": "p3", "width": 1280, "height": 720, "file_size": 9000 },
                { "file_id": "MIDDLE", "file_unique_id": "p2", "width": 320, "height": 200, "file_size": 900 },
            ],
            "audio": { "file_id": "AUD1", "file_unique_id": "a1", "mime_type": "audio/mpeg" },
            "video": { "file_id": "VID1", "file_unique_id": "v1", "file_name": "clip.mp4", "mime_type": "video/mp4" },
            "voice": { "file_id": "VOI1", "file_unique_id": "o1", "file_size": 55 },
        }));
        let found = telegram
            .incoming(&json!({ "message": with }), &me())
            .unwrap();
        assert_eq!(found.text, "the report");
        let file = |id: &str, name: &str, kind: Option<&str>, size: Option<u64>, url: &str| {
            IncomingAttachment {
                id: id.into(),
                name: name.into(),
                mime_type: kind.map(str::to_owned),
                size_bytes: size,
                url: url.into(),
            }
        };
        assert_eq!(
            found.attachments,
            [
                file(
                    "u1",
                    "q3 report.pdf",
                    Some("application/pdf"),
                    Some(1234),
                    "DOC1"
                ),
                file(
                    "p3",
                    "photo-41.jpg",
                    Some("image/jpeg"),
                    Some(9000),
                    "LARGE"
                ),
                file("a1", "audio-41", Some("audio/mpeg"), None, "AUD1"),
                file("v1", "clip.mp4", Some("video/mp4"), None, "VID1"),
                file("o1", "voice-41.ogg", Some("audio/ogg"), Some(55), "VOI1"),
            ]
        );
    }

    #[test]
    fn listening_asks_on_from_where_it_was_and_ends_when_told() {
        let stand = Stand::start();
        let telegram = stand.telegram();
        let first = || {
            fine(
                json!([{ "update_id": 10, "message": message(json!({})) }, { "update_id": 11, "poll": {} }]),
            )
        };
        // The first is not taken at once, so Telegram is asked for it again and gives it again.
        stand.answer("getUpdates", first());
        stand.answer("getUpdates", first());
        stand.answer("getUpdates", fine(json!([{ "update_id": 12, "edited_message": message(json!({ "edit_date": 1_700_000_060, "text": "hi!" })) }])));
        let taken = Taken::after(2);
        *taken.refuse.lock().unwrap() = 1;
        let started = std::time::Instant::now();
        telegram.listen(&taken.stop, &taken).unwrap();
        assert!(taken.up.load(Ordering::Relaxed) && started.elapsed() < Duration::from_secs(10));
        let messages = taken.messages.lock().unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| (&m.id[..], m.kind))
                .collect::<Vec<_>>(),
            [
                ("-100200:41", MessageKind::Message),
                ("-100200:41:edit:1700000060", MessageKind::Edit)
            ]
        );
        let asked: Vec<Value> = stand
            .asked("getUpdates")
            .iter()
            .map(Request::json)
            .collect();
        // Nothing to go on from at first; the same again after the refusal; then past each batch, also
        // past an update that is nothing for a bot; and once more at the end, to say that the last arrived.
        assert_eq!(
            asked
                .iter()
                .map(|body| body["offset"].clone())
                .collect::<Vec<_>>(),
            [json!(null), json!(null), json!(12), json!(13)]
        );
        assert_eq!(
            asked[0]["allowed_updates"],
            json!(["message", "edited_message", "message_reaction"])
        );
        assert_eq!(
            (&asked[0]["timeout"], &asked[3]["timeout"]),
            (&json!(1), &json!(0))
        );

        // Told to stop before it began, it asks for nothing new.
        let before = stand.asked("getUpdates").len();
        telegram
            .listen(&AtomicBool::new(true), &Taken::after(1))
            .unwrap();
        let asked = stand.asked("getUpdates");
        assert_eq!(
            (asked.len(), asked.last().unwrap().json()["timeout"].clone()),
            (before + 1, json!(0))
        );
    }

    #[test]
    fn listening_gives_up_on_a_token_that_is_refused() {
        let stand = Stand::start();
        stand.answer(
            "getUpdates",
            failing(409, "Conflict: terminated by other getUpdates request"),
        );
        let taken = Taken::after(1);
        let error = stand.telegram().listen(&taken.stop, &taken).unwrap_err();
        assert_eq!(
            error,
            ChannelError::Later(
                "Telegram (getUpdates): Conflict: terminated by other getUpdates request".into(),
                None
            )
        );
        stand.answer("getMe", failing(401, "Unauthorized"));
        assert!(matches!(
            stand.telegram().listen(&taken.stop, &taken),
            Err(ChannelError::Refused(_))
        ));
    }

    #[test]
    fn an_answer_stays_in_its_thread() {
        let stand = Stand::start();
        let telegram = stand.telegram();
        telegram
            .send(&place("-100200", None), "to **all** of <you> & `a<b`")
            .unwrap();
        telegram
            .send(&place("-100200", Some("5")), "in the topic")
            .unwrap();
        // No such topic: it is an answer to that message, and the next goes that way at once.
        stand.answer(
            "sendMessage",
            failing(400, "Bad Request: message thread not found"),
        );
        telegram
            .send(&place("-100200", Some("30")), "an answer")
            .unwrap();
        telegram
            .send(&place("-100200", Some("30")), "another")
            .unwrap();
        telegram
            .send(&place("@public_chat", None), "by name")
            .unwrap();
        let sent: Vec<Value> = stand
            .asked("sendMessage")
            .iter()
            .map(Request::json)
            .collect();
        assert_eq!(sent.len(), 6);
        assert_eq!(
            sent[0],
            json!({ "chat_id": -100200, "text": "to <b>all</b> of &lt;you&gt; &amp; <code>a&lt;b</code>", "parse_mode": "HTML", "link_preview_options": { "is_disabled": true } })
        );
        assert_eq!(
            (
                &sent[1]["message_thread_id"],
                &sent[1]["reply_to_message_id"]
            ),
            (&json!(5), &json!(null))
        );
        assert_eq!(
            (&sent[2]["message_thread_id"], &sent[2]["text"]),
            (&json!(30), &json!("an answer"))
        );
        for answer in &sent[3..5] {
            assert_eq!(
                (
                    &answer["message_thread_id"],
                    &answer["reply_to_message_id"],
                    &answer["allow_sending_without_reply"]
                ),
                (&json!(null), &json!(30), &json!(true))
            );
        }
        assert_eq!(sent[5]["chat_id"], json!("@public_chat"));
        assert!(matches!(
            telegram.send(&place("7", Some("not-a-number")), "x"),
            Err(ChannelError::Refused(_))
        ));
        assert_eq!(stand.asked("sendMessage").len(), 6);
    }

    #[test]
    fn what_telegram_cannot_read_goes_as_plain_text() {
        let stand = Stand::start();
        stand.answer(
            "sendMessage",
            failing(400, "Bad Request: can't parse entities: unexpected end tag"),
        );
        stand.telegram().send(&place("7", None), "**odd**").unwrap();
        let sent: Vec<Value> = stand
            .asked("sendMessage")
            .iter()
            .map(Request::json)
            .collect();
        assert_eq!(
            (&sent[0]["text"], &sent[0]["parse_mode"]),
            (&json!("<b>odd</b>"), &json!("HTML"))
        );
        assert_eq!(
            (&sent[1]["text"], &sent[1]["parse_mode"]),
            (&json!("**odd**"), &json!(null))
        );
        // Another refusal is one.
        stand.answer("sendMessage", failing(400, "Bad Request: chat not found"));
        assert_eq!(
            stand.telegram().send(&place("7", None), "hi"),
            Err(ChannelError::Refused(
                "Telegram (sendMessage): Bad Request: chat not found".into()
            ))
        );
    }

    #[test]
    fn markdown_becomes_what_telegram_reads() {
        assert_eq!(
            html(
                "# Title\n**Done**: see [docs](https://a.b) & `a<b **c**`\n```rust\nlet **x** = <1>;\n```\n- one"
            ),
            "<b>Title</b>\n<b>Done</b>: see docs (https://a.b) &amp; <code>a&lt;b **c**</code>\n<pre>let **x** = &lt;1&gt;;\n</pre>\n- one"
        );
        // Nothing of its own markup gets through, and what is not closed is no code.
        assert_eq!(
            html("<b>x</b> <a href=\"tg://user?id=1\">you</a>"),
            "&lt;b&gt;x&lt;/b&gt; &lt;a href=\"tg://user?id=1\"&gt;you&lt;/a&gt;"
        );
        assert_eq!(html("a ` b"), "a ` b");
        assert_eq!(html("a ```\nb"), "a ```\nb");
    }

    #[test]
    fn long_texts_go_out_in_at_most_six_pieces() {
        let stand = Stand::start();
        let telegram = stand.telegram();
        assert_eq!(telegram.split(" short "), ["short"]);
        let lines = "긴 줄입니다\n".repeat(700);
        let parts = telegram.split(&lines);
        assert!(
            parts.len() == 2 && parts.iter().all(|part| part.chars().count() <= MAX_CHARS),
            "{}",
            parts.len()
        );
        let endless = telegram.split(&"x".repeat(100_000));
        assert!(endless.len() == 6 && endless.last().unwrap().contains("more in Nightherd"));
        let message = OutgoingMessage {
            text: lines,
            ..Default::default()
        };
        assert_eq!(
            telegram
                .send_message(&place("7", Some("5")), &message)
                .unwrap(),
            "900"
        );
        let sent = stand.asked("sendMessage");
        assert!(
            sent.len() == 2
                && sent
                    .iter()
                    .all(|part| part.json()["message_thread_id"] == 5)
        );
    }

    #[test]
    fn a_card_and_files_go_out_with_the_text() {
        let stand = Stand::start();
        let telegram = stand.telegram();
        let card = json!({
            "title": "Deploy", "body": "Ready to go.", "fields": [{ "label": "Env", "value": "prod" }],
            "actions": [{ "label": "Open", "url": "https://a.b/c" }, { "label": "Odd", "url": "javascript:alert(1)" }, { "label": "Later" }],
        });
        let file = OutgoingAttachment {
            name: "../re\"port\r\n.txt".into(),
            mime_type: Some("text/plain".into()),
            bytes: b"line one\nline two".to_vec(),
        };
        stand.answer("sendDocument", fine(json!({ "message_id": 901 })));
        let message = OutgoingMessage {
            text: "Here it is.".into(),
            attachments: vec![file],
            card: Some(card),
        };
        assert_eq!(
            telegram
                .send_message(&place("-100200", Some("5")), &message)
                .unwrap(),
            "901"
        );

        let sent = stand.asked("sendMessage");
        assert_eq!(sent.len(), 1);
        let body = sent[0].json();
        assert_eq!(
            body["text"],
            json!(
                "Here it is.\n\n<b>Deploy</b>\nReady to go.\nEnv: prod\n[Odd]: javascript:alert(1)\n[Later]"
            )
        );
        assert_eq!(
            body["reply_markup"],
            json!({ "inline_keyboard": [[{ "text": "Open", "url": "https://a.b/c" }]] })
        );
        assert_eq!(body["message_thread_id"], json!(5));

        let documents = stand.asked("sendDocument");
        assert_eq!(documents.len(), 1);
        let boundary = documents[0]
            .kind
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap()
            .to_owned();
        let text = documents[0].text();
        assert!(text.contains(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n-100200\r\n")), "{text}");
        assert!(
            text.contains("name=\"message_thread_id\"\r\n\r\n5\r\n"),
            "{text}"
        );
        // The name is one name, and cannot begin a header of its own.
        assert!(text.contains("name=\"document\"; filename=\"report.txt\"\r\nContent-Type: text/plain\r\n\r\nline one\nline two\r\n"), "{text}");
        assert!(text.ends_with(&format!("--{boundary}--\r\n")));

        // Nothing at all is nothing to send.
        assert!(matches!(
            telegram.send_message(&place("7", None), &OutgoingMessage::default()),
            Err(ChannelError::Refused(_))
        ));
        // Once something is out, what fails after it may not be sent again by itself.
        stand.answer("sendDocument", failing(400, "Bad Request: file is too big"));
        let again = OutgoingMessage {
            text: "Here.".into(),
            attachments: vec![OutgoingAttachment {
                name: "a".into(),
                mime_type: None,
                bytes: vec![1],
            }],
            card: None,
        };
        let error = telegram
            .send_message(&place("7", None), &again)
            .unwrap_err();
        assert_eq!(
            error,
            ChannelError::Unsure(
                "Telegram (sendDocument): Bad Request: file is too big; a part of it was posted"
                    .into()
            )
        );
    }

    #[test]
    fn a_file_is_fetched_by_its_id() {
        let stand = Stand::start();
        let telegram = stand.telegram();
        stand.answer("getFile", fine(json!({ "file_id": "DOC1", "file_size": 9, "file_path": "documents/q3 report.pdf" })));
        stand.answer(
            "file/documents/q3%20report.pdf",
            (200, b"%PDF-1.7\n".to_vec()),
        );
        let (bytes, name, kind) = telegram.fetch_file("DOC1").unwrap();
        assert_eq!(
            (&bytes[..], &name[..], kind.as_deref()),
            (&b"%PDF-1.7\n"[..], "q3 report.pdf", None)
        );
        assert_eq!(
            stand.asked("getFile")[0].json(),
            json!({ "file_id": "DOC1" })
        );

        // Too large, by what Telegram says and by what it sends.
        stand.answer(
            "getFile",
            fine(json!({ "file_size": MAX_FILE_BYTES + 1, "file_path": "documents/big.bin" })),
        );
        assert_eq!(
            telegram.fetch_file("BIG1"),
            Err(ChannelError::Refused(
                "Telegram (file): it is larger than 20 MB".into()
            ))
        );
        assert!(stand.asked("file/documents/big.bin").is_empty());

        // A path that would lead elsewhere is not asked for.
        for path in [
            "../../bot1:x/getMe",
            "/etc/passwd",
            "a/../b",
            "a?b=c",
            "a#b",
            "a\\b",
            "",
            "a//b",
        ] {
            stand.answer("getFile", fine(json!({ "file_path": path })));
            assert_eq!(
                telegram.fetch_file("ODD1"),
                Err(ChannelError::Refused(
                    "Telegram (file): Telegram gave no path to it".into()
                )),
                "{path}"
            );
        }
        // Nor a file id that is none.
        let before = stand.asked("getFile").len();
        for id in ["", "a/b", "a b", "../x", "a?b"] {
            assert!(
                matches!(telegram.fetch_file(id), Err(ChannelError::Refused(_))),
                "{id}"
            );
        }
        assert_eq!(stand.asked("getFile").len(), before);

        stand.answer(
            "getFile",
            fine(json!({ "file_path": "documents/gone.pdf" })),
        );
        stand.answer("file/documents/gone.pdf", (404, Vec::new()));
        assert_eq!(
            telegram.fetch_file("GONE"),
            Err(ChannelError::Refused(
                "Telegram (file): 404 Not Found".into()
            ))
        );
    }

    #[test]
    fn a_download_that_is_larger_than_it_said_is_cut_off() {
        let web = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = web.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in web.incoming() {
                let mut stream = stream.unwrap();
                let _ = read_request(&stream);
                // No length, and more than is taken.
                let _ = stream.write_all(b"HTTP/1.1 200 X\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(&vec![b'x'; 4096]);
            }
        });
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        let get = || http.get(format!("http://{address}/x")).send().unwrap();
        assert!(matches!(limited(get(), 1000), Err(None)));
        assert_eq!(limited(get(), 4096).unwrap().len(), 4096);
    }
}
