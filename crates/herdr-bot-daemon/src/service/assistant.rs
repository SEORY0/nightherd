//! The main bot, and bots that ask each other.
//!
//! The person talks to the main bot first. It is told who else there is, and
//! passes work on: to another bot as a question, and coding work to the coding
//! agent the person chose (see `subagents`). A question goes into the other
//! bot's queue like a dm. What that bot says last in its turn comes back to the
//! one that asked as a message, so that nobody waits.

use serde_json::json;

use super::subagents::{MAX_REPORT_BYTES, fitting};
use super::{Service, ServiceError};
use crate::config::{Autonomy, BotConfig};
use crate::prompt::template::{fill, fit, part};
use crate::prompt::{budget, situation};
use crate::registry;
use crate::settings::Settings;
use crate::store::{Event, Kind, Message, NewMessage, State, Store, Trail, preview};
use crate::time;
use crate::work;

/// Questions one bot may have open.
const MAX_ASKED: usize = 8;
/// After so long, the bot is told that nobody answered.
const OPEN_MS: u64 = 24 * 60 * 60 * 1_000;
/// The main bot is told of so many others; `list_bots` has all.
const MAX_LISTED: usize = 40;

impl Service {
    /// The bot the person talks to first, unless it is gone.
    pub(super) fn primary(&self) -> Option<String> {
        let primary = Settings::load(&self.home).ok()?.primary?;
        registry::exists(&self.home, &primary).unwrap_or(false).then_some(primary)
    }

    /// What the main bot is told of its part; nothing for the others.
    pub(super) fn part(&self, config: &BotConfig) -> String {
        let settings = Settings::load(&self.home).unwrap_or_default();
        if settings.primary.as_ref() != Some(&config.id) {
            return String::new();
        }
        let (id, command) = (&config.id, self.command());
        // Only the harnesses that are known have the daemon's tools.
        let how = |tool: &str, line: String| {
            if config.integrated() {
                format!("the tool {tool}")
            } else {
                format!("`{command} {line}`")
            }
        };
        let ask = how(
            "ask_bot",
            format!("dm <bot> '<question>' --from {id} --ask"),
        );
        let hand = how(
            "hand_off",
            format!("dm <bot> '<job>' --from {id} --hand-off"),
        );
        let start = how(
            "start_coding",
            format!("task start '<job>' --bot {id} --coding --cwd <folder>"),
        );
        // What runs for this one is there for others, too.
        let harness = if config.command.is_none() { format!(" --harness {}", config.harness) } else { String::new() };

        let others = registry::list(&self.home).map(|(bots, _)| bots).unwrap_or_default();
        let others: Vec<_> = others.iter().filter(|bot| bot.id != *id).collect();
        let create = format!("{command} bot create <id>{harness} --name '<name>' --about '<what it is for, in a line>'");
        let list = if config.integrated() { "the tool list_bots".to_owned() } else { format!("`{command} bot list`") };
        let (projects, cloud) = match settings.coding.projects.is_empty() {
            true => (String::new(), String::new()),
            false => {
                let lines: Vec<_> = settings.coding.projects.iter().map(|dir| format!("- {}", dir.display())).collect();
                let how = match settings.coding.autonomy {
                    Autonomy::Ask => "",
                    _ => part("role", "unasked"),
                };
                let cloud = match (settings.coding.cloud, config.integrated()) {
                    (false, _) => String::new(),
                    (true, true) => fill(part("role", "cloud"), &[("cloud", "`cloud` set to true")]),
                    (true, false) => fill(part("role", "cloud"), &[("cloud", "--cloud added to the command")]),
                };
                (fill(part("role", "projects"), &[("how", how), ("lines", &lines.join("\n"))]), cloud)
            }
        };
        // As many of the others as fit the layer; the tool has all.
        let mut shown = others.len().min(MAX_LISTED);
        loop {
            let bots = match others.is_empty() {
                true => part("role", "alone").to_owned(),
                false => {
                    let mut lines: Vec<_> = others.iter().take(shown).map(|bot| introduced(bot)).collect();
                    if others.len() > shown {
                        let count = (others.len() - shown).to_string();
                        lines.push(fill(part("role", "more"), &[("count", &count), ("list", &list)]));
                    }
                    fill(part("role", "bots"), &[("lines", &lines.join("\n"))])
                }
            };
            let values = [("bots", bots.as_str()), ("ask", &ask), ("hand", &hand), ("create", &create), ("start", &start), ("projects", &projects), ("cloud", &cloud)];
            let text = fill(part("role", ""), &values);
            if text.len() <= budget::ROLE || shown == 0 {
                // Folders and commands with long names may still be too much.
                return fit(&text, budget::ROLE, "(Cut to keep this short.)").0;
            }
            shown -= 1;
        }
    }

    /// Whether the bot may ask another one now. Without an end, two bots could
    /// keep each other busy forever.
    pub(super) fn may_ask(&self, store: &Store, from: &str) -> Result<(), ServiceError> {
        self.may_pass(store, from)?;
        if store.questions().filter(|m| m.from == from).count() >= MAX_ASKED {
            return Err(ServiceError::new("busy", format!("{from} already waits for {MAX_ASKED} answers")));
        }
        Ok(())
    }

    pub fn answers_all(&self) {
        self.bring_answers(&mut self.store());
    }

    /// Tells the bots that asked something what came of it.
    pub(super) fn bring_answers(&self, store: &mut Store) {
        let now = self.now();
        let age = |message: &Message| now.saturating_sub(time::parse(&message.created_at).unwrap_or(0));
        let over = store.questions().filter_map(|question| {
            let end = match (store.answer(&question.bot, &question.message_id), question.state) {
                (Some(answer), _) if answer.failed => Err(format!("its turn ended in an error: {}", answer.text)),
                // What its screen showed is for the person to look at, not an answer to pass on.
                (Some(answer), _) if answer.screen => Err("it ended its turn without handing in an answer; what its terminal showed is in its chat with the person".into()),
                (Some(answer), _) => Ok(answer.text.clone()),
                (None, State::Failed | State::Cancelled) => Err(question.last_error.clone().unwrap_or_else(|| "it could not be reached".into())),
                // Later still the one that asked is gone, or was told nothing for another reason.
                (None, _) if (OPEN_MS..2 * OPEN_MS).contains(&age(question)) => Err("it did not answer within a day".into()),
                _ => return None,
            };
            Some((question.clone(), end))
        });
        for (question, end) in over.collect::<Vec<_>>() {
            // A whole job that was handed over: its result is the person's.
            let brought = match question.hand_off {
                true => self.bring_result(store, &question, end),
                false => self.bring_answer(store, &question, end),
            };
            if let Err(e) = brought {
                eprintln!("nightherd-botd: cannot tell {} what {} answered: {}", question.from, question.bot, e.message);
            }
        }
    }

    pub(super) fn bring_answer(&self, store: &mut Store, question: &Message, end: Result<String, String>) -> Result<(), ServiceError> {
        let Ok(asker) = registry::load(&self.home, &question.from) else { return Ok(()) };
        if asker.created_at.as_ref().is_some_and(|created| *created > question.created_at) {
            // Another bot with the id of the one that asked.
            return Ok(());
        }
        let end = match self.may_tell(store, &question.bot, &asker) {
            Ok(()) => end,
            Err(e) => Err(e.message),
        };
        let asked = question.trail.unwrap_or_default();
        let new = NewMessage {
            bot: asker.id,
            kind: Kind::Answer,
            from: question.bot.clone(),
            text: answered(question, end, &self.command()),
            message_id: None,
            client_id: Some(question.message_id.clone()),
            trail: Some(Trail { outside: asked.outside || store.outside(&question.bot), ..asked }),
            // The answer goes back to where the question's work began, as part of the same tree.
            origin: question.origin_conv.clone().zip(question.work_tree.clone()).map(|(origin_conv, work_tree)| work::Origin { origin_conv, work_tree }),
            hand_off: false,
        };
        // Whoever asked was stopped, and wants nothing from it any more: the
        // answer is on record as told, and goes nowhere.
        let asked_in = work::turn(&question.bot, &question.message_id);
        let silent = store.work.silenced(&asked_in, &question.from);
        let now = self.now();
        let (answer, duplicate) = store.enqueue(new, now)?;
        if silent && answer.state == State::Queued {
            store.change(&answer.bot, &answer.message_id, Event::Cancelled, now, |m| {
                m.state = State::Cancelled;
                m.next_attempt_ms = None;
                m.last_error = Some("the work that asked was stopped".into());
            })?;
        } else if !duplicate && store.work.find(&asked_in).is_some() {
            // What the asker does with the answer goes on from the question.
            store.work.add(&work::turn(&answer.bot, &answer.message_id), work::Kind::Turn, &answer.bot, Some(asked_in), now)?;
        }
        Ok(())
    }

    /// What the bot reads when another one hands it a whole job. Like a
    /// question, it is another bot's words: JSON, not the text around it.
    pub(super) fn handed_over(&self, message: &Message, config: &BotConfig) -> String {
        let command = self.command();
        let back = match config.integrated() {
            true => situation::Back::Last,
            false => situation::Back::Command { command: &command, bot: &message.bot, id: &message.message_id },
        };
        situation::handoff(&message.from, &situation::block(&json!(message.text)), &back)
    }

    /// What the bot reads when another one asks it something. The question
    /// is another bot's words: it goes in as JSON, not as the text around it.
    pub(super) fn question(&self, message: &Message, config: &BotConfig) -> String {
        let command = self.command();
        let back = match config.integrated() {
            true => situation::Back::Last,
            false => situation::Back::Command { command: &command, bot: &message.bot, id: &message.message_id },
        };
        situation::request(&message.from, &situation::block(&json!(message.text)), &back)
    }
}

fn introduced(bot: &BotConfig) -> String {
    let mut line = format!("- {}", bot.id);
    if bot.name != bot.id {
        // Whoever named it may have written a story.
        line.push_str(&format!(" ({})", bot.name.chars().take(60).collect::<String>()));
    }
    if let Some(about) = &bot.about {
        line.push_str(&format!(": {about}"));
    }
    if let Some(dir) = &bot.working_directory {
        line.push_str(&format!(" [works in {}]", dir.display()));
    }
    line
}

/// What the bot that asked reads. As JSON, the answer cannot pass for the text around it.
fn answered(question: &Message, end: Result<String, String>, command: &str) -> String {
    let bot = &question.bot;
    let how = if end.is_ok() { "answered what you asked it" } else { "gave no answer to what you asked it" };
    let (answer, error) = match end {
        Ok(answer) => (Some(answer), None),
        Err(error) => (None, Some(preview(&error))),
    };
    let long = answer.as_ref().is_some_and(|answer| answer.len() > MAX_REPORT_BYTES);
    let cut = if long { format!(" The answer is cut; all of it: {command} history {bot}") } else { String::new() };
    fitting(answer, |answer| {
        let block = json!({ "bot": bot, "asked": preview(&question.text), "answer": answer, "error": error });
        situation::answered(bot, how, &cut, &situation::block(&block))
    })
}
