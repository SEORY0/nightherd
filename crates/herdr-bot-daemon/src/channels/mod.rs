//! Channels: messengers outside Nightherd, where people the person lets in can talk to bots.
//!
//! An [`Adapter`] speaks one messenger's protocol and nothing else: what it
//! receives and sends are plain [`Incoming`] messages, texts and
//! [`OutgoingMessage`]s. Who may write,
//! which bot reads it and what may go out is decided in `service::channels`,
//! the same for every messenger. A new one needs an adapter, a [`Messenger`]
//! and the names of its tokens.

pub mod secrets;
pub mod slack;
pub mod store;
pub mod telegram;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::io;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use secrets::Secrets;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Messenger {
    Slack,
    Telegram,
}

/// One token a messenger needs: its name, where the command line finds it, and
/// how it begins.
pub struct Token {
    pub name: &'static str,
    pub variable: &'static str,
    pub prefix: &'static str,
}

impl Messenger {
    pub fn title(self) -> &'static str {
        match self {
            Messenger::Slack => "Slack",
            Messenger::Telegram => "Telegram",
        }
    }

    pub fn tokens(self) -> &'static [Token] {
        match self {
            Messenger::Slack => &slack::TOKENS,
            Messenger::Telegram => &telegram::TOKENS,
        }
    }

    /// What its adapter can do beyond plain text.
    pub fn capabilities(self) -> Capabilities {
        match self {
            Messenger::Slack => slack::CAPABILITIES,
            Messenger::Telegram => telegram::CAPABILITIES,
        }
    }

    /// Fails when a token is missing; nothing is sent yet.
    pub fn adapter(self, secrets: Secrets) -> io::Result<Arc<dyn Adapter>> {
        match self {
            Messenger::Slack => Ok(Arc::new(slack::Slack::new(secrets, slack::api()?)?)),
            Messenger::Telegram => Ok(Arc::new(telegram::Telegram::new(secrets, telegram::api()?)?)),
        }
    }
}

impl FromStr for Messenger {
    type Err = io::Error;

    fn from_str(name: &str) -> io::Result<Self> {
        match name {
            "slack" => Ok(Messenger::Slack),
            "telegram" => Ok(Messenger::Telegram),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("no messenger {name:?}; there are slack and telegram"))),
        }
    }
}

/// Where a conversation is: a channel, or one thread in it. Both are the messenger's own ids.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Place {
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
}

/// What happened to a message in the messenger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    /// Somebody wrote one.
    #[default]
    Message,
    /// The text of an earlier one was changed.
    Edit,
    /// An earlier one was taken away.
    Delete,
    /// Somebody put an emoji on an earlier one.
    Reaction,
}

/// A file that came with a message. Its bytes are fetched only when wanted
/// (see [`Adapter::fetch_file`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingAttachment {
    /// The messenger's id of the file.
    pub id: String,
    /// As the sender named it. Never a path to write to as it is.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// What `fetch_file` takes: an address, or the messenger's reference to the file.
    pub url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Incoming {
    /// The same each time the messenger sends this message.
    pub id: String,
    pub place: Place,
    /// Where an answer goes.
    pub reply_to: Place,
    /// The sender's id. Names can be changed by anyone, so they decide nothing.
    pub from: String,
    pub text: String,
    /// To nobody but this app.
    pub direct: bool,
    pub mentions_us: bool,
    pub kind: MessageKind,
    /// The messenger's own id of this message in its channel (Slack's `ts`,
    /// Telegram's `message_id`), for edits and reactions to find it later.
    pub external_id: Option<String>,
    /// Of an edit, a delete or a reaction: the `external_id` of the message it is about.
    pub target_id: Option<String>,
    /// Of a reaction: the emoji, as the messenger names it.
    pub reaction: Option<String>,
    pub attachments: Vec<IncomingAttachment>,
    /// When it was written, by the messenger's clock, if it says.
    pub at_ms: Option<u64>,
}

/// A file a bot sends along.
#[derive(Clone, PartialEq, Eq)]
pub struct OutgoingAttachment {
    pub name: String,
    pub mime_type: Option<String>,
    pub bytes: Vec<u8>,
}

/// Without the bytes.
impl fmt::Debug for OutgoingAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OutgoingAttachment({:?}, {} bytes)", self.name, self.bytes.len())
    }
}

/// What goes out as one answer: a text (Markdown), files, and a card (see
/// `cards`, and [`card_text`] for what an adapter reads of it).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutgoingMessage {
    pub text: String,
    pub attachments: Vec<OutgoingAttachment>,
    pub card: Option<Value>,
}

/// What a messenger's adapter can do beyond plain text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub threads: bool,
    pub attachments: bool,
    pub reactions: bool,
    pub edits: bool,
    pub backfill: bool,
    pub cards: bool,
}

/// Why something did not work. The text never has a token in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelError {
    /// It will not work before the person changes something.
    Refused(String),
    /// Nothing was posted; try again, after so many milliseconds if it says so.
    Later(String, Option<u64>),
    /// It may have been posted all the same.
    Unsure(String),
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (ChannelError::Refused(message) | ChannelError::Later(message, _) | ChannelError::Unsure(message)) = self;
        f.write_str(message)
    }
}

/// What the adapter calls while it listens.
pub trait Sink {
    /// The connection is there.
    fn up(&self);
    /// `Ok` once the message is on record (or not wanted): only then may the
    /// adapter tell the messenger that it arrived.
    fn take(&self, message: Incoming) -> io::Result<()>;
}

pub trait Adapter: Send + Sync {
    /// Receives until `stop` is set or the connection ends. The caller connects
    /// again, at once after `Ok`.
    fn listen(&self, stop: &AtomicBool, sink: &dyn Sink) -> Result<(), ChannelError>;

    /// Cuts a long text (Markdown) into messages the messenger takes.
    fn split(&self, text: &str) -> Vec<String>;

    /// Posts one of them.
    fn send(&self, to: &Place, text: &str) -> Result<(), ChannelError>;

    /// What was written in `place` after `since_cursor` (the `external_id` of
    /// the last message that was handled), oldest first and at most about
    /// `limit`: what the daemon missed while it was off. A messenger that
    /// keeps what it did not deliver, and sends it on `listen`, has nothing here.
    fn backfill(&self, _place: &Place, _since_cursor: Option<&str>, _limit: usize) -> Result<Vec<Incoming>, ChannelError> {
        Ok(Vec::new())
    }

    /// The bytes of an attachment (its `url`), with a name and a type where
    /// the messenger says them.
    fn fetch_file(&self, _file_ref: &str) -> Result<(Vec<u8>, String, Option<String>), ChannelError> {
        Err(ChannelError::Refused("this messenger has no files to fetch".into()))
    }

    /// Posts a whole answer and returns the messenger's id of what was
    /// posted last (empty where it gives none). Without more than this, the
    /// text alone goes out: files and the card are left out.
    fn send_message(&self, to: &Place, message: &OutgoingMessage) -> Result<String, ChannelError> {
        self.send(to, &message.text).map(|()| String::new())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
}

/// The lines of a card, for a messenger that shows text: what it is called
/// first, then what it says. Reads the shapes of `cards` (`link`, `items`,
/// `progress`, `handoff`, `table`) and the plain `title`, `body`, `fields`
/// and `actions`. Whatever else a card has is left out.
pub fn card_lines(card: &Value) -> (Option<String>, Vec<String>) {
    let text = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    let first = |of: &Value, keys: &[&str]| keys.iter().find_map(|key| text(&of[*key]));
    let title = first(card, &["title", "label"]);
    let mut lines = Vec::new();
    lines.extend(first(card, &["body", "summary", "text"]));
    if let Some(percent) = card["progress"].as_f64() {
        lines.push(format!("{}%", percent.clamp(0.0, 100.0).round()));
    }
    if let (Some(to), Some(what)) = (text(&card["to"]), text(&card["what"])) {
        lines.push(format!("Handed to {to}: {what}"));
    }
    lines.extend(text(&card["url"]));
    for field in card["fields"].as_array().into_iter().flatten() {
        match (first(field, &["label", "name", "title"]), first(field, &["value", "text"])) {
            (Some(label), Some(value)) => lines.push(format!("{label}: {value}")),
            (label, value) => lines.extend(label.or(value)),
        }
    }
    for item in card["items"].as_array().into_iter().flatten() {
        let Some(said) = text(item).or_else(|| text(&item["text"])) else { continue };
        let status = text(&item["status"]).map(|status| format!(" [{status}]")).unwrap_or_default();
        let url = text(&item["url"]).map(|url| format!(" ({url})")).unwrap_or_default();
        lines.push(format!("- {said}{status}{url}"));
    }
    let cells = |row: &Value| row.as_array().map(|cells| cells.iter().map(|cell| text(cell).unwrap_or_default()).collect::<Vec<_>>().join(" | "));
    lines.extend(cells(&card["columns"]));
    lines.extend(card["rows"].as_array().into_iter().flatten().filter_map(cells));
    for action in card["actions"].as_array().into_iter().flatten() {
        let Some(label) = text(action).or_else(|| first(action, &["label", "title", "text"])) else { continue };
        let url = text(&action["url"]).map(|url| format!(": {url}")).unwrap_or_default();
        lines.push(format!("[{label}]{url}"));
    }
    (title, lines)
}

/// A card as plain text: for a messenger without cards, and for what a
/// notification shows of one.
pub fn card_text(card: &Value) -> String {
    let (title, lines) = card_lines(card);
    title.into_iter().chain(lines).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messengers_have_names_and_tokens() {
        for (name, messenger, title, tokens) in [("slack", Messenger::Slack, "Slack", 2), ("telegram", Messenger::Telegram, "Telegram", 1)] {
            assert_eq!(name.parse::<Messenger>().unwrap(), messenger);
            assert_eq!((messenger.title(), messenger.tokens().len()), (title, tokens));
            assert_eq!(serde_json::to_value(messenger).unwrap(), json!(name));
        }
        assert!("irc".parse::<Messenger>().unwrap_err().to_string().contains("slack and telegram"));
    }

    #[test]
    fn kinds_are_written_in_small_letters_and_a_message_is_the_default() {
        assert_eq!(serde_json::to_value(MessageKind::Reaction).unwrap(), json!("reaction"));
        assert_eq!(serde_json::from_value::<MessageKind>(json!("delete")).unwrap(), MessageKind::Delete);
        let plain = Incoming::default();
        assert_eq!((plain.kind, plain.external_id, plain.attachments.len()), (MessageKind::Message, None, 0));
    }

    /// An adapter from before these: text only.
    struct Plain(std::sync::Mutex<Vec<String>>);

    impl Adapter for Plain {
        fn listen(&self, _: &AtomicBool, _: &dyn Sink) -> Result<(), ChannelError> {
            Ok(())
        }
        fn split(&self, text: &str) -> Vec<String> {
            vec![text.to_owned()]
        }
        fn send(&self, _: &Place, text: &str) -> Result<(), ChannelError> {
            self.0.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    #[test]
    fn an_adapter_without_more_sends_the_text_and_says_what_it_cannot() {
        let plain = Plain(Default::default());
        let place = Place { channel: "C1".into(), thread: None };
        let message = OutgoingMessage { text: "hi".into(), card: Some(json!({"title": "T"})), ..Default::default() };
        assert_eq!(plain.send_message(&place, &message), Ok(String::new()));
        assert_eq!(*plain.0.lock().unwrap(), ["hi"]);
        assert_eq!(plain.backfill(&place, Some("1"), 10), Ok(Vec::new()));
        assert!(matches!(plain.fetch_file("x"), Err(ChannelError::Refused(_))));
        assert_eq!(plain.capabilities(), Capabilities::default());
    }

    #[test]
    fn a_card_reads_as_text() {
        let card = json!({
            "title": "Deploy", "body": "Ready to go.", "fields": [{"label": "Env", "value": "prod"}, {"name": "By", "value": "ada"}],
            "actions": [{"label": "Open", "url": "https://a.b/c"}, "Later"], "script": "ignored",
        });
        assert_eq!(card_text(&card), "Deploy\nReady to go.\nEnv: prod\nBy: ada\n[Open]: https://a.b/c\n[Later]");
        let items = json!({"kind": "items", "title": "Plan", "items": [{"text": "one", "status": "done"}, {"text": "two", "url": "https://x.y"}]});
        assert_eq!(card_text(&items), "Plan\n- one [done]\n- two (https://x.y)");
        let table = json!({"kind": "table", "columns": ["a", "b"], "rows": [["1", "2"], ["3", "4"]]});
        assert_eq!(card_text(&table), "a | b\n1 | 2\n3 | 4");
        assert_eq!(card_text(&json!({"kind": "progress", "label": "Build", "progress": 40})), "Build\n40%");
        assert_eq!(card_text(&json!({"kind": "handoff", "to": "ops", "what": "the release"})), "Handed to ops: the release");
        assert_eq!(card_text(&json!({"kind": "link", "title": "Docs", "url": "https://a.b", "summary": "Read"})), "Docs\nRead\nhttps://a.b");
        assert_eq!(card_text(&json!(7)), "");
    }
}
