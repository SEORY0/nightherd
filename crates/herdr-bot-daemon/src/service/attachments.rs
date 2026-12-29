//! Files and images in chats (see `blobs`): what the person attaches to a
//! message, how a bot gets it, and what a bot puts into the chat itself with
//! `attach`. Also `say`: a message of a bot while it still works.
//!
//! What a bot shows in a turn goes to the chat that the turn is of: its own
//! with the person, or the room whose message began the turn. That, and how
//! much of each kind a turn may show, is kept here for `card` and `react`
//! too (see `rich`).
//!
//! The store of blobs is the person's. A bot gets what was sent to it under
//! `.state/inbox/<bot>/files`, and adds to the store only through `attach`,
//! which looks at where the file is first.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{Params, Reply, Service, ServiceError, to_json};
use crate::blobs::{self, Attachment, Blobs, MAX_ATTACHMENTS};
use crate::config::BotConfig;
use crate::harness::Image;
use crate::registry;
use crate::review::{self, Asked, Attaching, Outcome, Places};
use crate::settings::Settings;
use crate::store::Kind as MessageKind;
use crate::store::Message;
use crate::timeline::{Kind, NewEntry, bot_conv, message_entry, room_conv};

/// How many files a bot puts into the chat in one turn.
pub const MAX_ATTACHED_PER_TURN: u32 = 10;
/// How many messages a bot sends with `say` in one turn, and how long each is.
pub const MAX_SAID_PER_TURN: u32 = 20;
pub const MAX_SAY_BYTES: usize = 4000;
/// How many cards a bot shows in one turn, and how often it changes them.
pub const MAX_CARDS_PER_TURN: u32 = 10;
pub const MAX_CARD_UPDATES_PER_TURN: u32 = 100;
/// How many reactions a bot sets or takes back in one turn.
pub const MAX_REACTIONS_PER_TURN: u32 = 20;
/// What a bot writes below a file it attaches.
const MAX_CAPTION_BYTES: usize = 2000;
/// Without a turn that the daemon knows of, the counts begin anew after this.
const NO_TURN_WINDOW_MS: u64 = 5 * 60_000;

/// What each bot showed in its turn so far.
#[derive(Default)]
pub(super) struct Shown {
    counts: Mutex<HashMap<String, Count>>,
}

#[derive(Default)]
struct Count {
    turn: Option<String>,
    since_ms: u64,
    /// By [`What`].
    shown: [u32; 5],
}

/// What is counted.
#[derive(Clone, Copy)]
pub(super) enum What {
    Attached,
    Said,
    Card,
    CardUpdate,
    Reaction,
}

impl What {
    /// The most of it in a turn, and what the bot did so often, in words
    /// around that number.
    fn most(self) -> (u32, &'static str, &'static str) {
        match self {
            Self::Attached => (MAX_ATTACHED_PER_TURN, "put", "files into the chat"),
            Self::Said => (MAX_SAID_PER_TURN, "sent", "messages with say"),
            Self::Card => (MAX_CARDS_PER_TURN, "showed", "cards"),
            Self::CardUpdate => (MAX_CARD_UPDATES_PER_TURN, "changed cards", "times"),
            Self::Reaction => (MAX_REACTIONS_PER_TURN, "reacted", "times"),
        }
    }
}

/// Where what a bot shows in its turn goes.
pub(super) struct Place {
    /// The conversation: the bot's own, or the room whose message began the turn.
    pub conv: String,
    /// The turn there, as the entries of that conversation name it.
    pub turn: Option<String>,
    /// The entry of the message that began the turn.
    pub began: Option<String>,
}

impl Service {
    fn blobs(&self) -> Blobs {
        Blobs::of(&self.home)
    }

    // The store

    /// The person adds a file to the store, to send it with a message later.
    pub(super) fn blob_add(&self, params: Params) -> Reply {
        params.only(&["path", "name", "caller"])?;
        self.person_only(&params)?;
        let path = PathBuf::from(params.text("path")?);
        if !path.is_absolute() {
            let error = "blob.add takes an absolute path: the daemon does not run where you are";
            return Err(ServiceError::new("invalid", error));
        }
        let name = params.optional::<String>("name")?;
        let blob = self.blobs().add(&path, name.as_deref())?;
        Ok(json!({ "blob": to_json(&blob)? }))
    }

    /// The person's window asks for an image where it can show it: a copy
    /// inside the app's home, which is the only place it loads images from.
    pub(super) fn blob_view(&self, params: Params) -> Reply {
        params.only(&["id", "app_home", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let app_home = PathBuf::from(params.text("app_home")?);
        let blobs = self.blobs();
        let Some(blob) = blobs.get(&id)? else {
            return Err(ServiceError::new("not_found", format!("no blob {id:?}")));
        };
        let path = blobs.view(&app_home, &blob)?;
        Ok(json!({ "path": path, "blob": to_json(&blob)? }))
    }

    /// The person's window asks for a file where the person can open it: a
    /// copy under the name the chat shows (`name`, or the one it was first
    /// kept with), in a folder of its own inside the app's home. `open` says
    /// whether it is of a kind that a press may open; anything else is only
    /// shown in its folder.
    pub(super) fn blob_open(&self, params: Params) -> Reply {
        params.only(&["id", "app_home", "name", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let app_home = PathBuf::from(params.text("app_home")?);
        let blobs = self.blobs();
        let Some(blob) = blobs.get(&id)? else {
            return Err(ServiceError::new("not_found", format!("no blob {id:?}")));
        };
        let name = params.optional::<String>("name")?;
        let blob = match name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => blobs.named(blob, name),
            _ => blob,
        };
        let (path, open) = blobs.open(&app_home, &blob)?;
        Ok(json!({ "path": path, "open": open, "blob": to_json(&blob)? }))
    }

    pub(super) fn blob_get(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        match self.blobs().get(&id)? {
            Some(blob) => Ok(json!({ "blob": to_json(&blob)? })),
            None => Err(ServiceError::new("not_found", format!("no blob {id:?}"))),
        }
    }

    /// The files a message names in `attachments`: each the id of a blob, an
    /// absolute path, or `{"id": ...}` or `{"path": ..., "name": ...}`. Only
    /// the person attaches this way; a bot has `attach`.
    pub(super) fn attached(&self, params: &Params) -> Result<Vec<Attachment>, ServiceError> {
        let Some(named) = params.optional::<Vec<Value>>("attachments")? else {
            return Ok(Vec::new());
        };
        if named.is_empty() {
            return Ok(Vec::new());
        }
        self.person_only(params)?;
        if named.len() > MAX_ATTACHMENTS {
            let error = format!("a message can have at most {MAX_ATTACHMENTS} files");
            return Err(ServiceError::new("invalid", error));
        }
        let blobs = self.blobs();
        let mut attachments: Vec<Attachment> = Vec::new();
        for one in &named {
            let (id, path, name) = match one {
                Value::String(text) if blobs::is_id(text) => (Some(text.as_str()), None, None),
                Value::String(text) => (None, Some(text.as_str()), None),
                one => (
                    one["id"].as_str(),
                    one["path"].as_str(),
                    one["name"].as_str(),
                ),
            };
            let attachment = match (id, path) {
                (Some(id), _) => {
                    let found = blobs.get(id)?;
                    let found = found
                        .ok_or_else(|| ServiceError::new("not_found", format!("no blob {id:?}")))?;
                    // Under the name it has in this message, if that is another one.
                    match name {
                        Some(name) => blobs.named(found, name),
                        None => found,
                    }
                }
                (None, Some(path)) if Path::new(path).is_absolute() => {
                    blobs.add(Path::new(path), name)?
                }
                (None, Some(path)) => {
                    let error = format!("{path:?} is neither a blob nor an absolute path");
                    return Err(ServiceError::new("invalid", error));
                }
                (None, None) => {
                    let error = "an attachment is the id of a blob, an absolute path, or an object with id or path";
                    return Err(ServiceError::new("invalid", error));
                }
            };
            // The same file twice in a message is once.
            if !attachments.iter().any(|known| known.id == attachment.id) {
                attachments.push(attachment);
            }
        }
        Ok(attachments)
    }

    // To a bot

    /// What `bot` is told of the files that came with a message: each with
    /// its name, kind, size and where it reads it. With `inline`, its harness
    /// takes images in the message itself: those are returned for that, and
    /// the line says so. A file that cannot be given is named with the reason
    /// instead of being left out.
    pub(super) fn attachments_told(
        &self,
        bot: &str,
        message: &Message,
        inline: bool,
    ) -> (Option<String>, Vec<Image>) {
        if message.attachments.is_empty() {
            return (None, Vec::new());
        }
        let blobs = self.blobs();
        let mut images = Vec::new();
        let files = message
            .attachments
            .iter()
            .map(|file| match blobs.give(bot, file) {
                Ok(path) => {
                    let shown = inline && file.inline_image();
                    if shown {
                        images.push(Image {
                            path: path.clone(),
                            mime: file.mime.clone(),
                            sha256: file.sha256.clone(),
                        });
                    }
                    let shown = if shown {
                        ", shown to you as an image"
                    } else {
                        ""
                    };
                    format!("{} at {}{shown}", file.line(), path.display())
                }
                Err(e) => format!("{}: it cannot be read ({e})", file.line()),
            });
        let files = files.collect::<Vec<_>>().join("; ");
        (Some(files), images)
    }

    /// The same for a bot in a terminal, which is always told where the
    /// files are: what goes below the message that is typed.
    pub(super) fn attachments_typed(&self, bot: &str, message: &Message) -> String {
        match self.attachments_told(bot, message, false).0 {
            Some(files) => format!("\n[nightherd] Attachments: {files}"),
            None => String::new(),
        }
    }

    // From a bot

    /// Where the bot works: what a path it names is relative to.
    fn works_in(&self, config: &BotConfig) -> Result<PathBuf, ServiceError> {
        match &config.working_directory {
            Some(dir) => Ok(dir.clone()),
            None => Ok(self.home.bot(&config.id)?.dir),
        }
    }

    /// Where what the bot shows now goes: into the room, in a turn that a
    /// message of a room began and while the bot is still a member there,
    /// and else into its own chat with the person.
    pub(super) fn place_of(&self, bot: &str) -> Place {
        let active = self.active_turn(bot);
        let store = self.store();
        let began = active.as_ref().and_then(|id| store.get(bot, id));
        let key = began
            .filter(|message| message.kind == MessageKind::Room)
            .and_then(|message| message.client_id.as_ref());
        let room = key
            .and_then(|key| store.rooms.delivery_of(key, bot))
            .filter(|(room, _)| room.has(bot));
        if let Some((room, message)) = room {
            // The turn stays the room's when the person took its message
            // back: what the bot still shows is never moved into another
            // conversation. Only the message itself is no longer there.
            let began = (!message.deleted).then(|| message_entry(&message.message_id));
            return Place {
                conv: room_conv(&room.id),
                turn: Some(message.turn_id.clone()),
                began,
            };
        }
        drop(store);
        Place {
            conv: bot_conv(bot),
            began: active.as_deref().map(message_entry),
            turn: active,
        }
    }

    /// Where the bot's turn shows things, if it may show one more of `what` in it.
    pub(super) fn may_show(&self, bot: &str, what: What) -> Result<Place, ServiceError> {
        let turn = self.active_turn(bot);
        let now = self.now();
        {
            let mut counts = self.shown.counts.lock().unwrap();
            let count = counts.entry(bot.to_owned()).or_default();
            let stale = turn.is_none() && now.saturating_sub(count.since_ms) > NO_TURN_WINDOW_MS;
            if count.turn != turn || stale {
                *count = Count {
                    turn: turn.clone(),
                    since_ms: now,
                    ..Count::default()
                };
            }
            let (most, did, of) = what.most();
            if count.shown[what as usize] >= most {
                let error = format!(
                    "you {did} {most} {of} in this turn, which is the most. Put the rest into your answer"
                );
                return Err(ServiceError::new("limit", error));
            }
        }
        Ok(self.place_of(bot))
    }

    pub(super) fn showed(&self, bot: &str, what: What) {
        let mut counts = self.shown.counts.lock().unwrap();
        let count = counts.entry(bot.to_owned()).or_default();
        count.shown[what as usize] += 1;
    }

    /// Whether the bot may put the file at `path` into its chat: `path` is
    /// where the file really is (see `review::resolved`). Never the
    /// daemon's own records or a place where keys are kept. What is in its
    /// folder it may; anything else is looked at as if it were about to read
    /// it (see `review`), and what that would ask the person about is not
    /// attached: there is no card to wait at here.
    fn may_attach(&self, config: &BotConfig, cwd: &Path, path: &Path) -> Result<(), ServiceError> {
        let bot = config.id.as_str();
        let places = Places::of(&self.home, bot)?;
        let refuse = |why: String| {
            self.audited(
                &format!("bot:{bot}"),
                Some(bot),
                "review",
                format!("attach {}: {why}", path.display()),
                "denied",
            );
            Err(ServiceError::new("not_allowed", why))
        };
        match review::attaching(&places, cwd, path) {
            Attaching::Never(why) => return refuse(format!("not attached. {why}")),
            Attaching::Own => return Ok(()),
            Attaching::Elsewhere => {}
        }
        let args = json!({ "file_path": path });
        let asked = Asked {
            bot,
            tool: "Read",
            args: &args,
            cwd,
            places: &places,
            autonomy: config.autonomy,
            outside: self.store().outside(bot),
            coding: Settings::load(&self.home)
                .is_ok_and(|settings| settings.coding.agent.is_some()),
        };
        let verdict = review::decide(&asked, &review::load(&self.home));
        match verdict.outcome {
            Outcome::Allow => Ok(()),
            Outcome::Deny => refuse(format!("not attached. {}", verdict.reason)),
            Outcome::Ask | Outcome::Review => refuse(format!(
                "not attached: the file is outside the folder where you work, and reading it there needs the person's word. {} \
                 Ask the person, or attach a copy that is in your folder",
                verdict.reason
            )),
        }
    }

    /// `attach`: a bot puts a file or an image that it made into its chat.
    pub(super) fn chat_attach(&self, params: Params) -> Reply {
        params.only(&["bot", "path", "name", "text", "caller"])?;
        let bot = params.text("bot")?;
        let config = registry::load(&self.home, &bot)?;
        let named = params.text("path")?;
        if named.trim().is_empty() {
            return Err(ServiceError::new(
                "invalid",
                "attach needs the path of a file",
            ));
        }
        let caption = params.optional::<String>("text")?.unwrap_or_default();
        let caption = caption.trim();
        if caption.len() > MAX_CAPTION_BYTES {
            let error = format!(
                "the text below a file can have at most {MAX_CAPTION_BYTES} bytes; say more in your answer"
            );
            return Err(ServiceError::new("invalid", error));
        }
        let cwd = self.works_in(&config)?;
        let named = review::named(named.trim(), &cwd);
        // Where it really is, found once: that is what is looked at, and
        // that very file is what is copied. A link is never followed after
        // the look.
        let path = review::resolved(&named);
        self.may_attach(&config, &cwd, &path)?;
        let place = self.may_show(&bot, What::Attached)?;
        // Called what the bot called it, wherever that led.
        let name = params.optional::<String>("name")?;
        let called = named.file_name().map(|name| name.to_string_lossy());
        let name = name.or(called.map(|name| name.into_owned()));
        let attachment = self.blobs().add_unlinked(&path, name.as_deref())?;
        let mut body = json!({ "attachments": [to_json(&attachment)?] });
        if !caption.is_empty() {
            body["text"] = json!(caption);
        }
        let new = NewEntry {
            id: None,
            author: bot_conv(&bot),
            kind: Kind::Attachment,
            turn: place.turn,
            reply_to: None,
            body,
        };
        let Some(entry) = self.chat_add_to(&place.conv, new) else {
            return Err(ServiceError::new(
                "io",
                "the file could not be added to the chat",
            ));
        };
        self.showed(&bot, What::Attached);
        Ok(
            json!({ "bot": bot, "conv": place.conv, "entry": entry.id, "attachment": entry.body["attachments"][0] }),
        )
    }

    /// `say`: a message of the bot's in its chat, at once, while it works on.
    pub(super) fn chat_say(&self, params: Params) -> Reply {
        params.only(&["bot", "text", "caller"])?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        let text = params.text("text")?;
        let text = text.trim();
        if text.is_empty() {
            return Err(ServiceError::new("invalid", "say needs text"));
        }
        if text.len() > MAX_SAY_BYTES {
            let error = format!(
                "a message in between can have at most {MAX_SAY_BYTES} bytes; keep it short, and put the rest into your answer"
            );
            return Err(ServiceError::new("invalid", error));
        }
        let place = self.may_show(&bot, What::Said)?;
        let body = json!({ "text": text, "source": "say" });
        let new = NewEntry {
            id: None,
            author: bot_conv(&bot),
            kind: Kind::Text,
            turn: place.turn,
            reply_to: None,
            body,
        };
        let Some(entry) = self.chat_add_to(&place.conv, new) else {
            return Err(ServiceError::new(
                "io",
                "the message could not be added to the chat",
            ));
        };
        self.showed(&bot, What::Said);
        Ok(json!({ "bot": bot, "conv": place.conv, "entry": entry.id }))
    }
}
