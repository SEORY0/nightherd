//! The bots' browsers (see `browser`): who may do what with one, and what
//! the person is asked first.
//!
//! A bot opens pages, reads them, clicks, types, takes pictures, lists what
//! was downloaded, uploads a file and hands the browser over. In this
//! order: who asks (the bot, by where the request comes from), a look at
//! the element, what that look means (`review::browser`), the person's word
//! at a card where it is needed, and only then the step itself.
//!
//! | Step | What happens |
//! | --- | --- |
//! | open, read, screenshot, downloads, status | run at once |
//! | a click on a link or a plain button, typing into a plain field | run at once |
//! | typing into a field for a password, a code, a card or an identity number | refused: the bot hands the browser over |
//! | a click that sends, pays, deletes, posts or signs in; typing with `submit` | a card each time; no rule allows it |
//! | an upload | only a file of the bot's own, and a card each time |
//! | any step in a turn that somebody outside began | a card |
//!
//! What a page says is somebody else's word. Once a bot took a page in, its
//! turn counts as one that read from outside ([`Service::page_seen`]): what
//! it then wants to change waits for the person, in its harness, in a
//! connected app and in memory alike.
//!
//! In a handover the browser is the person's: they act on it through
//! pictures, from the app or from a paired device, and say when they are
//! done. What they do there, that they are done, and closing a browser are
//! theirs alone. What they type is written down nowhere.

use ring::digest::{Context, SHA256};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::attachments::What;
use super::connectors::shown;
use super::{HERDR, Params, Reply, Service, ServiceError, to_json};
use crate::audit;
use crate::browser::{Element, Handover, HandoverAction, Status, safety};
use crate::cards;
use crate::config::BotConfig;
use crate::registry;
use crate::replies;
use crate::review::{self, BrowserStep, Outcome};
use crate::settings::Settings;
use crate::store::{Kind as MessageKind, NewMessage};
use crate::timeline::{Kind as EntryKind, NewEntry, bot_conv};

/// The browser's tools, as a bot has them (see `tools::catalog`).
pub(super) const TOOLS: [&str; 9] = [
    "browser_open",
    "browser_read",
    "browser_click",
    "browser_type",
    "browser_screenshot",
    "browser_downloads",
    "browser_upload",
    "browser_handover",
    "browser_status",
];
/// Why a turn that took a page in is asked about from then on.
pub(super) const PAGE_SEEN: &str = "This turn read a web page, and what a page says decides nothing: what the turn changes from here on waits for you.";
/// The name of the daemon's tools at a harness: what the person's rules name.
const OWN_TOOLS: &str = "mcp__herdr__";
/// Without a turn that the daemon knows of, a page counts as read for this long.
const NO_TURN_WINDOW_MS: u64 = 5 * 60_000;
/// How many lines of the history are given at most.
const MAX_HISTORY: usize = 500;
const DEFAULT_HISTORY: usize = 50;

/// Whether `name` is one of the browser's tools, which is decided about
/// where it is called.
pub(super) fn is_tool(name: &str) -> bool {
    TOOLS.contains(&name)
}

/// Whether a tool of the daemon's hands a bot what a page wrote.
pub(super) fn reads_page(tool: &str) -> bool {
    matches!(
        tool,
        "browser_open" | "browser_read" | "browser_click" | "browser_type"
    )
}

/// What the daemon keeps about the browsers beside the browsers themselves.
#[derive(Default)]
pub(super) struct Browsing {
    /// The turn in which each bot last took a page in, and when.
    seen: Mutex<HashMap<String, (Option<String>, u64)>>,
    /// The handover of each bot that is under way: its id, its card in the
    /// chat, and whether the person was told of it.
    cards: Mutex<HashMap<String, Card>>,
}

struct Card {
    handover: String,
    entry: Option<String>,
    reason: String,
    at: String,
    told: bool,
}

fn refused(why: impl Into<String>) -> ServiceError {
    ServiceError::new("refused", why)
}

/// How many bytes a file has and their SHA-256, in hex: what an upload
/// that the person allowed is held to.
fn file_digest(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Context::new(&SHA256);
    let mut buffer = vec![0; 64 * 1024];
    let mut bytes = 0_u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        hash.update(&buffer[..read]);
    }
    let hash = hash.finish();
    let hex = hash.as_ref().iter().map(|byte| format!("{byte:02x}"));
    Ok((bytes, hex.collect()))
}

/// A browser that is with the person, as its bot is told of it: that it
/// is, since when and why, and nothing of the page they are at, which
/// may be where they sign in or pay.
fn hidden_from_bot(mut status: Status) -> Status {
    if let Some(handover) = &mut status.handover {
        handover.url.clear();
        handover.title.clear();
        handover.screenshot_blob.clear();
        status.url.clear();
        status.title.clear();
        status.domain.clear();
        status.last_screenshot = None;
    }
    status
}

/// What a card and the record say of an element: what the page says of
/// it, cut short. Never what was typed into it.
fn element_json(element: &Element) -> Value {
    let cut = |text: &str| text.chars().take(200).collect::<String>();
    json!({
        "tag": element.tag, "type": element.kind, "text": cut(&element.text), "label": cut(&element.label),
        "name": cut(&element.name), "href": cut(&element.href), "form_action": cut(&element.form_action),
    })
}

impl Service {
    // Whether a page was read

    /// Writes down that the bot took in what a page says, in the turn it is at.
    fn page_taken(&self, bot: &str) {
        let turn = self.active_turn(bot);
        let mut seen = self.browsing.seen.lock().unwrap();
        seen.insert(bot.to_owned(), (turn, self.now()));
    }

    /// Whether the bot took a page in during the turn it is at: what it
    /// does from then on is asked about like a turn that began outside.
    /// Never called with the store held.
    pub(super) fn page_seen(&self, bot: &str) -> bool {
        let Some((turn, at)) = self.browsing.seen.lock().unwrap().get(bot).cloned() else {
            return false;
        };
        let now = self.active_turn(bot);
        match (&turn, &now) {
            (Some(then), Some(now)) => then == now,
            // No turn that the daemon knows of, then and now: for a while.
            (None, None) => self.now().saturating_sub(at) <= NO_TURN_WINDOW_MS,
            _ => false,
        }
    }

    // Who asks, and what for

    fn browser_bot(&self, params: &Params) -> Result<BotConfig, ServiceError> {
        Ok(registry::load(&self.home, &params.text("bot")?)?)
    }

    /// A browser lives in the daemon: a command that stands in for one
    /// would end it with itself.
    fn browser_runs(&self) -> Result<(), ServiceError> {
        if self.options.sessions {
            return Ok(());
        }
        let why = format!(
            "a browser runs in the daemon, which is not running. Start it: {} serve",
            self.command()
        );
        Err(ServiceError::new("not_running", why))
    }

    /// Tells whoever follows the bot's chat how its browser is now, and why.
    fn browser_changed(&self, bot: &str, action: &str) {
        let status = self.browser.status(bot).unwrap_or_default();
        self.tell(
            bot,
            "browser",
            json!({ "bot": bot, "action": action, "browser": browser_json(&status) }),
        );
    }

    /// The outcome of a step for the record, and for whoever follows.
    fn browser_did<T>(
        &self,
        actor: &str,
        bot: &str,
        summary: String,
        action: &str,
        done: std::io::Result<T>,
    ) -> Result<T, ServiceError> {
        match &done {
            Ok(_) => self.audited(actor, Some(bot), "browser", summary, "ran"),
            Err(e) => self.audited(
                actor,
                Some(bot),
                "browser",
                format!("{summary}: {}", shown(&e.to_string())),
                "failed",
            ),
        }
        // Also after a failure: the page may be another one by now.
        self.browser_changed(bot, action);
        Ok(done?)
    }

    /// Whether a step runs: by the person's rules, then by what the look at
    /// the page told (`review::browser`). Where the person is to say, waits
    /// for their word at a card in the bot's chat, as a connected app's call
    /// does (see `connectors`). `given` is what the card shows of the call,
    /// and `about` the page and the element.
    #[allow(clippy::too_many_arguments)]
    fn browser_gate(
        &self,
        config: &BotConfig,
        actor: &str,
        tool: &str,
        step: BrowserStep,
        given: &Value,
        about: Value,
        summary: &str,
    ) -> Result<(), ServiceError> {
        let bot = config.id.as_str();
        let outside = self.store().outside(bot);
        let noted = |outcome: &str, by: &str, reason: &str| {
            self.audited(
                audit::DAEMON,
                Some(bot),
                "review",
                format!("{summary} ({by}: {reason})"),
                outcome,
            );
        };
        let deny = |by: &str, reason: &str| {
            noted("denied", by, reason);
            Err(refused(format!("refused: {reason}")))
        };
        // The person's rules that hold back, under the name a harness has for the tool.
        let whole = format!("{OWN_TOOLS}{tool}");
        let cwd = config
            .working_directory
            .clone()
            .or_else(|| self.home.bot(bot).ok().map(|paths| paths.dir));
        let ruled = match (cwd, review::Places::of(&self.home, bot)) {
            (Some(cwd), Ok(places)) => {
                let asked = review::Asked {
                    bot,
                    tool: &whole,
                    args: given,
                    cwd: &cwd,
                    places: &places,
                    autonomy: config.autonomy,
                    outside,
                    coding: Settings::load(&self.home)
                        .is_ok_and(|settings| settings.coding.agent.is_some()),
                };
                Some(review::decide(&asked, &review::load(&self.home)))
                    .filter(|verdict| verdict.by == review::By::Rule)
            }
            _ => None,
        };
        let fixed = review::browser(step, outside);
        // A refusal of either; then a question of either, the fixed one first.
        if fixed.outcome == Outcome::Deny {
            return deny(fixed.by.word(), &fixed.reason);
        }
        let verdict = match ruled {
            Some(ruled) if ruled.outcome == Outcome::Deny => {
                return deny(ruled.by.word(), &ruled.reason);
            }
            Some(ruled) if ruled.outcome == Outcome::Ask && fixed.outcome != Outcome::Ask => ruled,
            _ => fixed,
        };
        if verdict.outcome != Outcome::Ask {
            return Ok(());
        }
        noted("asked", verdict.by.word(), &verdict.reason);
        let review = match &verdict.rule {
            Some(rule) => json!({ "by": verdict.by, "reason": verdict.reason, "rule": rule }),
            None => json!({ "by": verdict.by, "reason": verdict.reason }),
        };
        let turn = self.active_turn(bot);
        self.call_wait(
            config,
            None,
            actor,
            tool,
            given,
            turn,
            review,
            summary,
            ("browser", about),
        )
    }

    /// The look at an element that a step begins with, and the page it is on.
    fn browser_look(&self, bot: &str, selector: &str) -> Result<(Element, Status), ServiceError> {
        self.browser_runs()?;
        let element = self.browser.inspect_element(bot, selector)?;
        Ok((element, self.browser.status(bot)?))
    }

    // What a bot does

    /// How the bot's browser is.
    pub(super) fn browser_status(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        let config = self.browser_bot(&params)?;
        let mut status = self.browser.status(&config.id)?;
        if self.owner(&params)?.is_some() {
            // The title is the page's own word.
            if status.running {
                self.page_taken(&config.id);
            }
            // While the person has the browser, the page is theirs alone.
            status = hidden_from_bot(status);
        }
        Ok(json!({ "bot": config.id, "browser": browser_json(&status) }))
    }

    /// What the bot's browser did, the newest first. The person's to look at.
    pub(super) fn browser_history(&self, params: Params) -> Reply {
        params.only(&["bot", "limit", "caller"])?;
        self.person_only(&params)?;
        let config = self.browser_bot(&params)?;
        let limit = params
            .optional::<usize>("limit")?
            .unwrap_or(DEFAULT_HISTORY);
        let visits = self.browser.history(&config.id, limit.min(MAX_HISTORY))?;
        Ok(json!({ "bot": config.id, "history": to_json(&visits)? }))
    }

    /// The files that the bot's browser downloaded.
    pub(super) fn browser_downloads(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        let config = self.browser_bot(&params)?;
        let downloads = self.browser.downloads(&config.id)?;
        let dir = self.browser.downloads_dir(&config.id)?;
        Ok(json!({ "bot": config.id, "dir": dir, "downloads": to_json(&downloads)? }))
    }

    /// Opens a web address in the bot's browser.
    pub(super) fn browser_open(&self, params: Params) -> Reply {
        params.only(&["bot", "url", "caller"])?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        let actor = self.connector_actor(&params, bot);
        self.browser_runs()?;
        // Refused here, before anybody is asked about it.
        let url = safety::validate_url(&params.text("url")?)?;
        let summary = format!("browser_open {}", shown(&safety::domain_of(&url)));
        // Somebody outside may have begun this turn: where it goes is the person's to say.
        if self.store().outside(bot) && self.owner(&params)?.is_some() {
            let given = json!({ "url": url });
            let about = json!({ "action": "open", "url": url, "domain": safety::domain_of(&url) });
            let step = BrowserStep::Click { risky: None };
            self.browser_gate(
                &config,
                &actor,
                "browser_open",
                step,
                &given,
                about,
                &summary,
            )?;
        }
        let opened = self.browser.open(bot, &url);
        // Also when it failed half way: the bot may have seen some of it.
        self.page_taken(bot);
        let opened = self.browser_did(&actor, bot, summary, "opened", opened)?;
        Ok(json!({ "bot": bot, "opened": to_json(&opened)? }))
    }

    /// What the page shows, as untrusted data.
    pub(super) fn browser_read(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        self.browser_runs()?;
        self.page_taken(bot);
        let read = self.browser.read(bot)?;
        self.browser_changed(bot, "read");
        Ok(json!({ "bot": bot, "read": to_json(&read)? }))
    }

    /// Clicks an element, after a look at what it is: a click that sends,
    /// pays, deletes or signs in waits for the person, and is then for the
    /// element as it was looked at.
    pub(super) fn browser_click(&self, params: Params) -> Reply {
        params.only(&["bot", "selector", "caller"])?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        let actor = self.connector_actor(&params, bot);
        let selector = params.text("selector")?;
        let (element, at) = self.browser_look(bot, &selector)?;
        self.page_taken(bot);
        let risky = element.risky.as_deref();
        let summary = match risky {
            Some(kind) => format!(
                "browser_click {} on {} (risky: {kind})",
                shown(&selector),
                shown(&at.domain)
            ),
            None => format!(
                "browser_click {} on {}",
                shown(&selector),
                shown(&at.domain)
            ),
        };
        let given = json!({ "selector": selector, "url": at.url, "element": element_json(&element), "risk": risky });
        let about = json!({
            "action": "click", "url": at.url, "domain": at.domain, "title": at.title,
            "selector": selector, "element": element_json(&element), "risk": risky,
        });
        self.browser_gate(
            &config,
            &actor,
            "browser_click",
            BrowserStep::Click { risky },
            &given,
            about,
            &summary,
        )?;
        // For the element that was looked at, and not for what the page put there since.
        let clicked = self
            .browser
            .click_inspected(bot, &selector, &element.fingerprint());
        self.page_taken(bot);
        let clicked = self.browser_did(&actor, bot, summary, "navigated", clicked)?;
        Ok(json!({ "bot": bot, "clicked": to_json(&clicked)?, "risk": risky }))
    }

    /// Types into a field. Never a secret; with `submit`, only at the person's word.
    pub(super) fn browser_type(&self, params: Params) -> Reply {
        params.only(&["bot", "selector", "text", "submit", "caller"])?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        let actor = self.connector_actor(&params, bot);
        let selector = params.text("selector")?;
        let text = params.text("text")?;
        let submit = params.flag("submit")?;
        let (element, at) = self.browser_look(bot, &selector)?;
        self.page_taken(bot);
        let sensitive = element.sensitive.as_deref();
        let summary = format!(
            "browser_type {} on {}{}{}",
            shown(&selector),
            shown(&at.domain),
            sensitive
                .map(|kind| format!(" (sensitive: {kind})"))
                .unwrap_or_default(),
            if submit { " (submit)" } else { "" },
        );
        // What would be sent is the person's to see. What a secret field was to get is not kept.
        let given = match sensitive {
            Some(_) => json!({ "selector": selector, "url": at.url }),
            None => {
                json!({ "selector": selector, "url": at.url, "element": element_json(&element), "text": text, "submit": submit })
            }
        };
        let about = json!({
            "action": "type", "url": at.url, "domain": at.domain, "title": at.title,
            "selector": selector, "element": element_json(&element), "risk": submit.then_some("submit"),
        });
        let step = BrowserStep::Type { sensitive, submit };
        self.browser_gate(
            &config,
            &actor,
            "browser_type",
            step,
            &given,
            about,
            &summary,
        )?;
        // The page may have changed while the person was asked.
        if self.browser.inspect_element(bot, &selector)?.fingerprint() != element.fingerprint() {
            let why = format!(
                "{selector:?} is not what it was when it was looked at: the page changed. Read the page again"
            );
            return self.browser_did(
                &actor,
                bot,
                summary,
                "navigated",
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    why,
                )),
            );
        }
        let typed = self.browser.type_text(bot, &selector, &text, submit);
        self.page_taken(bot);
        let typed = self.browser_did(&actor, bot, summary, "navigated", typed)?;
        Ok(json!({ "bot": bot, "typed": to_json(&typed)?, "submitted": submit }))
    }

    /// A picture of the page, kept as a blob, and put into the chat unless
    /// `attach` is false.
    pub(super) fn browser_screenshot(&self, params: Params) -> Reply {
        params.only(&["bot", "attach", "caller"])?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        let attach = params.optional::<bool>("attach")?.unwrap_or(true);
        self.browser_runs()?;
        // Before the picture is taken: one that cannot be shown is not made.
        let place = match attach {
            true => Some(self.may_show(bot, What::Attached)?),
            false => None,
        };
        let shot = self.browser.screenshot(bot, &self.blobs())?;
        self.page_taken(bot);
        let mut answer = json!({ "bot": bot, "screenshot": to_json(&shot)?, "attached": false });
        if let Some(place) = place {
            let name = format!("{}.png", safety::domain_of(&shot.url).replace(':', "-"));
            let attachment = self.blobs().named(shot.attachment.clone(), &name);
            let new = NewEntry {
                id: None,
                author: bot_conv(bot),
                kind: EntryKind::Attachment,
                turn: place.turn,
                reply_to: None,
                body: json!({ "attachments": [to_json(&attachment)?], "source": "browser", "url": shot.url }),
            };
            if let Some(entry) = self.chat_add_to(&place.conv, new) {
                self.showed(bot, What::Attached);
                answer["attached"] = json!(true);
                answer["conv"] = json!(place.conv);
                answer["entry"] = json!(entry.id);
            }
        }
        self.browser_changed(bot, "screenshot");
        Ok(answer)
    }

    /// Gives a file to a file field of the page: only one of the bot's
    /// own, and only at the person's word.
    pub(super) fn browser_upload(&self, params: Params) -> Reply {
        params.only(&["bot", "selector", "path", "caller"])?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        let actor = self.connector_actor(&params, bot);
        let selector = params.text("selector")?;
        let named = params.text("path")?;
        if named.trim().is_empty() {
            return Err(ServiceError::new(
                "invalid",
                "an upload needs the path of a file",
            ));
        }
        let cwd = match &config.working_directory {
            Some(dir) => dir.clone(),
            None => self.home.bot(bot)?.dir,
        };
        // Where it really is, found once: that is what is looked at, what
        // the person is shown, and the very file that is given.
        let path = review::resolved(&review::named(named.trim(), &cwd));
        let called = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let summary = format!("browser_upload {} to {}", shown(&called), shown(&selector));
        let places = review::Places::of(&self.home, bot)?;
        let given: [PathBuf; 2] = [
            self.browser.downloads_dir(bot)?,
            replies::inbox(&self.home, bot)?,
        ];
        if let Err(why) = review::uploading(&places, &cwd, &path, &given) {
            self.audited(
                &actor,
                Some(bot),
                "browser",
                format!("{summary}: {why}"),
                "refused",
            );
            return Err(refused(format!(
                "{called} is not uploaded. {why} Ask the person, or upload a copy that is in your folder"
            )));
        }
        let unread =
            |e: std::io::Error| std::io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        if !std::fs::metadata(&path).map_err(unread)?.is_file() {
            return Err(ServiceError::new(
                "invalid",
                format!("{called} is not a file: only a file can be uploaded"),
            ));
        }
        // What is in it now: the person's yes is for these bytes.
        let (size, sha256) = file_digest(&path).map_err(unread)?;
        let (element, at) = self.browser_look(bot, &selector)?;
        self.page_taken(bot);
        if element.field != "file" {
            return Err(ServiceError::new(
                "invalid",
                format!("{selector:?} is not a field for a file"),
            ));
        }
        let file = json!({ "name": called, "path": path, "bytes": size, "sha256": sha256 });
        // With the bytes and the field: a yes is for these, also when the bot
        // asks again after the person answered.
        let shown_args = json!({
            "selector": selector, "url": at.url, "path": path, "bytes": size, "sha256": sha256,
            "element": element_json(&element),
        });
        let about = json!({
            "action": "upload", "url": at.url, "domain": at.domain, "title": at.title,
            "selector": selector, "element": element_json(&element), "risk": "upload", "file": file,
        });
        self.browser_gate(
            &config,
            &actor,
            "browser_upload",
            BrowserStep::Upload,
            &shown_args,
            about,
            &summary,
        )?;
        // Still that file, with the very bytes that it had when the person
        // was asked: one of the same length that says something else is another.
        if review::resolved(&path) != path
            || file_digest(&path).ok() != Some((size, sha256.clone()))
        {
            let why = format!(
                "{called} is not what it was when the person allowed it: it changed. Ask again"
            );
            return self.browser_did(
                &actor,
                bot,
                summary,
                "navigated",
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    why,
                )),
            );
        }
        // Into the field that was looked at, and not one that the page put there since.
        let uploaded = self
            .browser
            .upload_inspected(bot, &selector, &element.fingerprint(), &path);
        let uploaded = self.browser_did(&actor, bot, summary, "navigated", uploaded)?;
        Ok(json!({ "bot": bot, "uploaded": to_json(&uploaded)?, "file": file }))
    }

    /// Hands the browser over to the person, with a card in the bot's chat
    /// that shows the page and says what they are to do.
    pub(super) fn browser_handover(&self, params: Params) -> Reply {
        params.only(&["bot", "reason", "caller"])?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        let actor = self.connector_actor(&params, bot);
        self.browser_runs()?;
        let reason = params.text("reason")?;
        // One line, with nothing in it that is or looks like a secret.
        let reason = shown(
            reason
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .as_str(),
        );
        let handover = self.browser.handover_start(bot, &reason, &self.blobs())?;
        self.page_taken(bot);
        // Before the card: a window takes a card for closed whose handover the browser does not have.
        self.browser_changed(bot, "handover_started");
        let what = format!(
            "{} needs you in its browser, at {}: {}",
            config.name,
            safety::domain_of(&handover.url),
            handover.reason
        );
        let card = cards::card(&json!({ "kind": "handoff", "to": "you", "what": what }))
            .unwrap_or(Value::Null);
        let new = NewEntry {
            id: None,
            author: bot_conv(bot),
            kind: EntryKind::Card,
            turn: self.active_turn(bot),
            reply_to: None,
            body: json!({ "card": card, "browser_handover": handover_json(bot, &handover, "waiting") }),
        };
        let entry = self.chat_add(bot, new).map(|entry| entry.id);
        self.browsing.cards.lock().unwrap().insert(
            bot.to_owned(),
            Card {
                handover: handover.id.clone(),
                entry: entry.clone(),
                reason: handover.reason.clone(),
                at: handover.started_at.clone(),
                told: false,
            },
        );
        self.audited(
            &actor,
            Some(bot),
            "browser",
            format!(
                "handed over at {}: {}",
                shown(&safety::domain_of(&handover.url)),
                handover.reason
            ),
            "asked",
        );
        Ok(
            json!({ "bot": bot, "handover": handover_json(bot, &handover, "waiting"), "entry": entry }),
        )
    }

    // What the person does

    /// One thing that the person does in a browser that was handed over to them.
    pub(super) fn browser_handover_action(&self, params: Params) -> Reply {
        params.only(&["bot", "action", "caller"])?;
        self.person_only(&params)?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        self.browser_runs()?;
        let Some(action) = params.optional::<HandoverAction>("action")? else {
            let why = "say what to do: {\"kind\": \"click\" | \"type\" | \"key\" | \"scroll\" | \"navigate\" | \"refresh\", ...}";
            return Err(ServiceError::new("invalid", why));
        };
        let view = self.browser.handover_action(bot, &action, &self.blobs());
        if view.is_err() {
            self.browser_changed(bot, "handover_updated");
        }
        let view = view?;
        self.handover_card(bot, &view.handover, "waiting");
        self.browser_changed(bot, "handover_updated");
        let mut answer = to_json(&view)?;
        answer["bot"] = json!(bot);
        answer["handover"] = handover_json(bot, &view.handover, "waiting");
        Ok(answer)
    }

    /// The person is done: the bot has its browser again, and is told so.
    pub(super) fn browser_handover_done(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        self.person_only(&params)?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        self.browser_runs()?;
        let Some(handover) = self.browser.handover(bot)? else {
            return Err(ServiceError::new(
                "invalid",
                format!("the browser of {bot} is not handed over to you"),
            ));
        };
        // If this fails, the browser is still theirs, and its card still says so.
        let returned = self.browser.handover_done(bot, &self.blobs());
        if returned.is_err() {
            self.browser_changed(bot, "handover_updated");
        }
        let returned = returned?;
        let handover = Handover {
            url: returned.place.url.clone(),
            title: returned.place.title.clone(),
            screenshot_blob: returned.screenshot_blob.clone(),
            ..handover
        };
        self.handover_card(bot, &handover, "done");
        self.browsing.cards.lock().unwrap().remove(bot);
        self.audited(
            audit::PERSON,
            Some(bot),
            "browser",
            format!(
                "handover {} done at {}",
                handover.id,
                shown(&returned.place.domain)
            ),
            "done",
        );
        self.browser_tell(
            bot,
            format!(
                "{HERDR} The person is done in your browser (handover {}): it is yours again, at {}. What they signed in to stays signed in. Read the page with browser_read and go on with what you were doing.",
                handover.id,
                json!(returned.place.url)
            ),
        );
        self.browser_changed(bot, "handover_done");
        Ok(
            json!({ "bot": bot, "returned": to_json(&returned)?, "handover": handover_json(bot, &handover, "done") }),
        )
    }

    /// Ends the bot's browser, also one that is handed over. Its profile stays.
    pub(super) fn browser_close(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        self.person_only(&params)?;
        let config = self.browser_bot(&params)?;
        let bot = config.id.as_str();
        let handover = self.browser.handover(bot)?;
        let closed = self.browser.close(bot)?;
        if let Some(handover) = handover {
            self.handover_card(bot, &handover, "closed");
            self.browser_tell(
                bot,
                format!(
                    "{HERDR} The person closed your browser instead of finishing the handover {}. Do not open that page again by yourself: ask them what to do.",
                    handover.id
                ),
            );
        }
        self.browsing.cards.lock().unwrap().remove(bot);
        if closed {
            self.audited(audit::PERSON, Some(bot), "browser", "closed", "done");
        }
        self.browser_changed(bot, "closed");
        Ok(json!({ "bot": bot, "closed": closed }))
    }

    // Handovers, for the rest of the daemon

    /// Changes the card of a handover to what the browser shows now.
    fn handover_card(&self, bot: &str, handover: &Handover, state: &str) {
        let entry = {
            let cards = self.browsing.cards.lock().unwrap();
            cards
                .get(bot)
                .filter(|card| card.handover == handover.id)
                .and_then(|card| card.entry.clone())
        };
        if let Some(entry) = entry {
            self.chat_update(
                bot,
                &entry,
                json!({ "browser_handover": handover_json(bot, handover, state) }),
            );
        }
    }

    /// Tells a bot what became of its browser while it did not have it.
    fn browser_tell(&self, bot: &str, text: String) {
        let queued = {
            let mut store = self.store();
            let trail = store.trail(bot);
            let new = NewMessage {
                bot: bot.to_owned(),
                kind: MessageKind::Tool,
                from: HERDR.into(),
                text,
                message_id: None,
                client_id: None,
                trail: Some(trail),
                origin: None,
                hand_off: false,
            };
            store.enqueue(new, self.now())
        };
        if let Err(e) = queued {
            eprintln!("nightherd-botd: cannot tell {bot} what became of its browser: {e}");
        }
    }

    /// The handovers that are still the person's, without those whose
    /// browser ended meanwhile: their cards say so from then on.
    fn handovers_open(&self) -> Vec<(String, String, String, String, bool)> {
        let known: Vec<(String, String)> = {
            let cards = self.browsing.cards.lock().unwrap();
            cards
                .iter()
                .map(|(bot, card)| (bot.clone(), card.handover.clone()))
                .collect()
        };
        for (bot, id) in known {
            let still = self
                .browser
                .handover(&bot)
                .ok()
                .flatten()
                .is_some_and(|handover| handover.id == id);
            if still {
                continue;
            }
            let gone = self.browsing.cards.lock().unwrap().remove(&bot);
            if let Some(entry) = gone.and_then(|card| card.entry) {
                // Only its state: the rest of the card stays as it was.
                let patch = self
                    .timeline
                    .get(&bot_conv(&bot), &entry)
                    .ok()
                    .flatten()
                    .map(|known| {
                        let mut handover = known.body["browser_handover"].clone();
                        handover["state"] = json!("closed");
                        json!({ "browser_handover": handover })
                    });
                if let Some(patch) = patch {
                    self.chat_update(&bot, &entry, patch);
                }
            }
        }
        let cards = self.browsing.cards.lock().unwrap();
        let open = cards.iter().map(|(bot, card)| {
            (
                bot.clone(),
                card.handover.clone(),
                card.reason.clone(),
                card.at.clone(),
                card.told,
            )
        });
        open.collect()
    }

    /// The daemon starts: no browser of a daemon before it is left, and so
    /// no handover. The cards that still say that one waits are closed.
    pub(super) fn browser_recover(&self) {
        // Only the daemon has browsers; a command that stands in for it has none to speak for.
        if !self.options.sessions {
            return;
        }
        let Ok((bots, _)) = registry::list(&self.home) else {
            return;
        };
        for config in bots {
            let conv = bot_conv(&config.id);
            if !self.timeline.exists(&conv) {
                continue;
            }
            let entries = match self.timeline.entries(&conv) {
                Ok(entries) => entries,
                Err(e) => {
                    eprintln!(
                        "nightherd-botd: cannot look for handovers in the chat of {}: {e}",
                        config.id
                    );
                    continue;
                }
            };
            for entry in entries {
                let mut handover = entry.body["browser_handover"].clone();
                if handover["state"] != "waiting" {
                    continue;
                }
                // Only its state: the rest of the card stays as it was.
                handover["state"] = json!("closed");
                self.chat_update(
                    &config.id,
                    &entry.id,
                    json!({ "browser_handover": handover }),
                );
            }
        }
    }

    /// For `overview`: the browsers that wait for the person.
    pub(super) fn handovers_waiting(&self) -> Vec<Value> {
        let open = self.handovers_open().into_iter();
        open.map(|(bot, id, reason, at, _)| json!({ "kind": "handover", "id": id, "bot": bot, "title": "browser", "text": reason, "at": at }))
            .collect()
    }

    /// Those that the person was not told of yet, each with its id for [`Self::handover_told`].
    pub(super) fn handover_notices(&self) -> Vec<(String, Value)> {
        let untold = self.handovers_open().into_iter().filter(|open| !open.4);
        let notices = untold.filter_map(|(bot, id, reason, ..)| {
            let config = registry::load(&self.home, &bot).ok()?;
            let text = format!("It needs you in its browser, and waits for you: {reason}");
            let notice = json!({ "kind": "asks", "bot": config.id, "name": config.name, "text": text, "handover": id });
            Some((format!("{}{id}", super::sessions::APPROVAL), notice))
        });
        notices.collect()
    }

    pub(super) fn handover_told(&self, id: &str) {
        let mut cards = self.browsing.cards.lock().unwrap();
        if let Some(card) = cards.values_mut().find(|card| card.handover == id) {
            card.told = true;
        }
    }

    /// The bot is gone: so are its browser, its profile and what it downloaded.
    pub(super) fn browser_forget(&self, bot: &str) {
        if let Err(e) = self.browser.forget(bot) {
            eprintln!("nightherd-botd: cannot remove the browser of {bot}: {e}");
        }
        self.browsing.seen.lock().unwrap().remove(bot);
        self.browsing.cards.lock().unwrap().remove(bot);
    }

    /// The daemon ends: so does every browser it started.
    pub fn close_browsers(&self) {
        self.browser.close_all();
    }
}

/// A browser's state as a window shows it.
fn browser_json(status: &Status) -> Value {
    let mut browser = serde_json::to_value(status).unwrap_or_default();
    if let Some(handover) = &status.handover {
        browser["handover"] = handover_json(&status.bot, handover, "waiting");
    }
    browser
}

/// A handover as its card has it: `waiting`, `done` or `closed`.
fn handover_json(bot: &str, handover: &Handover, state: &str) -> Value {
    json!({
        "handover_id": handover.id, "bot": bot, "reason": handover.reason, "url": handover.url, "title": handover.title,
        "domain": safety::domain_of(&handover.url), "screenshot_blob": handover.screenshot_blob,
        "started_at": handover.started_at, "state": state,
    })
}
