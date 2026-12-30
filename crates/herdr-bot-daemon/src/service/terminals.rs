//! Bots that run in a terminal of herdr-core: what the daemon knows of each
//! beside what core says, and what it makes up for (see `harness::terminal`).
//!
//! A program that reports its status (OSC 7501) is believed. Of one that says
//! nothing the daemon follows the turn itself: it works from the moment it was
//! typed to, until it hands in an answer, shows that it is ready again, or
//! its screen stood still for a while. The last is a guess, and is said to be.
//!
//! An answer comes from the hook of the harness, or from the bot itself with
//! the tool `reply`. A turn that ends without one leaves what the terminal
//! showed after the input, marked as taken from the screen.
//!
//! `<home>/.state/terminals/<bot>.json` remembers the turn under way and the
//! conversation to resume, and `<home>/.state/inbox/<bot>/` has the messages
//! that were too long to type.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use super::chat::{Ending, LISTENING};
use super::{Flushing, HERDR, Reply, Service, ServiceError, Slots};
use crate::config::{BotConfig, Driver};
use crate::core::{BOT_LABEL, Report, Status, Terminal};
use crate::files::write_atomic;
use crate::harness::registry::{self as harnesses, ReplyHook};
use crate::harness::terminal::{self, HISTORY_LINES, Still, StopTimes};
use crate::harness::{StatusSource, Stopped, ToolAccess};
use crate::ipc::Peer;
use crate::prompt::{Access, Reach};
use crate::replies;
use crate::store::{Kind, MAX_TEXT_BYTES, Message, NewMessage, NewReply, Turn, create_private_dir};
use crate::time;
use crate::tools::catalog;

/// Before the id of what a bot asks in its terminal, among the approvals.
pub(super) const TERMINAL_APPROVAL: &str = "terminal:";
/// So many turns in a row may begin with what tools from an answer returned.
const TOOL_CHAIN: u32 = 3;
/// How much of what was typed is kept to find its echo by.
const TYPED_BYTES: usize = 2_000;
/// What one tool returned is cut to this for the message that says it.
const RESULT_CHARS: usize = 4_000;
/// A message that was too long to type is kept this long for the bot to read.
const INBOX_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long things take with a program in a terminal.
#[derive(Clone, Copy, Debug)]
pub struct TerminalTimes {
    /// A program that says nothing gets its first message once its screen
    /// stood still this long.
    pub settle: Duration,
    /// And its turn is taken for over once its screen stood still this long.
    pub turn_still: Duration,
    /// After a program that reports left its work, its answer may still be on
    /// its way for this long.
    pub reply_grace: Duration,
    /// One that reports is given this long to begin the work it was typed.
    pub start_grace: Duration,
    pub stop: StopTimes,
}

impl Default for TerminalTimes {
    fn default() -> Self {
        Self {
            settle: Duration::from_secs(5),
            turn_still: Duration::from_secs(30),
            reply_grace: Duration::from_secs(3),
            start_grace: Duration::from_secs(10),
            stop: StopTimes {
                deadline: crate::harness::REDIRECT_WAIT,
                still: Duration::from_secs(2),
                poll: Duration::from_millis(200),
            },
        }
    }
}

#[derive(Default)]
pub(super) struct Terminals {
    /// By bot. Never held while core or the store is waited for.
    tracked: Mutex<HashMap<String, Tracked>>,
    /// Bots whose terminal is being looked at.
    looking: Slots,
}

/// What the daemon knows of a bot's terminal by itself.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Tracked {
    /// The terminal all of this is about.
    terminal: String,
    /// Its program says nothing of itself.
    silent: bool,
    /// Such a program was found to take messages.
    ready: bool,
    turn: Option<TurnNow>,
    /// How its last turn was found to be over.
    ended_by: Option<Ended>,
    /// The harness's name for the conversation, to go on with in a new terminal.
    handle: Option<String>,
    /// The terminal was started to go on with it, and took nothing yet.
    resuming: bool,
    /// Its program knows nothing of what was said before, and is told with its next message.
    recall: bool,
    /// Turns in a row that began with what tools from an answer returned.
    tool_chain: u32,
    /// The person's message that work was stopped for, when the terminal had
    /// to end for it: the next terminal is told so with that message.
    redirect: Option<String>,
    #[serde(skip)]
    still: Option<Still>,
    /// What the last look made of it.
    #[serde(skip)]
    status: Option<Status>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TurnNow {
    message_id: String,
    began_ms: u64,
    /// The end of what was typed.
    typed: String,
    /// The bot handed in its answer.
    #[serde(default)]
    replied: bool,
    /// A program that reports was seen at work since.
    #[serde(default)]
    seen_working: bool,
    #[serde(default)]
    idle_since_ms: Option<u64>,
    /// Something else was typed in since.
    #[serde(default)]
    mixed: bool,
    /// Its harness said that it ended in an error.
    #[serde(default)]
    failed: bool,
    /// What the terminal showed before. Gone after a restart of the daemon.
    #[serde(skip)]
    before: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Ended {
    /// The bot handed in an answer.
    Reply,
    /// Its program said so.
    Reported,
    /// Its screen showed what the registry says it shows when it is ready.
    Ready,
    /// Its screen stood still.
    Still,
    Stopped,
    /// Stopped for a message of the person, which is typed next.
    Redirected,
}

/// A bot's terminal as the daemon takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct View {
    /// What its program reports, or what the daemon makes of one that reports nothing.
    pub(super) status: Status,
    pub(super) source: StatusSource,
    /// The message whose turn is under way.
    pub(super) turn: Option<String>,
}

/// Whether the harness's own hook reports the bot's answers.
fn hooked(config: &BotConfig, known: &harnesses::Terminal) -> bool {
    config.command.is_none() && known.reply_hook.is_some()
}

fn hook_name(hook: ReplyHook) -> &'static str {
    match hook {
        ReplyHook::Claude => replies::CLAUDE,
        ReplyHook::Codex => replies::CODEX,
    }
}

fn clip_end(text: &str, most: usize) -> String {
    let from = text.ceil_char_boundary(text.len().saturating_sub(most));
    text[from..].to_owned()
}

impl Service {
    // What is known of a terminal

    fn tracked_path(&self, bot: &str) -> io::Result<PathBuf> {
        crate::paths::validate_bot_id(bot)?;
        Ok(self
            .home
            .state_dir()
            .join("terminals")
            .join(format!("{bot}.json")))
    }

    /// Changes what is known of the bot's terminal, and writes it down when
    /// something of it changed that outlives the daemon.
    fn track<R>(&self, bot: &str, change: impl FnOnce(&mut Tracked) -> R) -> R {
        let mut all = self.terminal_state.tracked.lock().unwrap();
        let tracked = all.entry(bot.to_owned()).or_insert_with(|| {
            let saved = self
                .tracked_path(bot)
                .ok()
                .and_then(|path| fs::read(path).ok());
            saved
                .and_then(|text| serde_json::from_slice(&text).ok())
                .unwrap_or_default()
        });
        let before = serde_json::to_vec(tracked).unwrap_or_default();
        let result = change(tracked);
        let after = serde_json::to_vec(tracked).unwrap_or_default();
        if before != after {
            let written = create_private_dir(&self.home.state_dir().join("terminals"))
                .and_then(|()| write_atomic(&self.tracked_path(bot)?, &after));
            if let Err(e) = written {
                // It costs a resume or the end of a turn after a restart, no more.
                eprintln!("nightherd-botd: cannot note the terminal of {bot}: {e}");
            }
        }
        result
    }

    fn tracked(&self, bot: &str) -> Tracked {
        self.track(bot, |tracked| tracked.clone())
    }

    /// What the registry knows of the bot's program in a terminal.
    pub(super) fn terminal_known(&self, config: &BotConfig) -> harnesses::Terminal {
        config.terminal_among(&self.harnesses().unwrap_or_default())
    }

    /// After the bot is deleted.
    pub(super) fn forget_terminal(&self, bot: &str) {
        self.terminal_state.tracked.lock().unwrap().remove(bot);
        if let Ok(path) = self.tracked_path(bot) {
            let _ = fs::remove_file(path);
        }
        if let Ok(inbox) = replies::inbox(&self.home, bot) {
            let _ = fs::remove_dir_all(inbox);
        }
    }

    /// Its program, or where it runs, is another one: the conversation of the
    /// old one is not there to go on with.
    pub(super) fn forget_conversation(&self, bot: &str) {
        self.track(bot, |tracked| {
            tracked.handle = None;
            tracked.resuming = false;
        });
    }

    /// The harness's hook named its conversation.
    pub(super) fn conversation_named(&self, config: &BotConfig, handle: Option<String>) {
        let Some(handle) = handle else { return };
        if config.driver.is_some_and(Driver::structured)
            || self.terminal_known(config).resume_args.is_empty()
            || config.command.is_some()
        {
            return;
        }
        self.track(&config.id, |tracked| tracked.handle = Some(handle));
    }

    // Starting

    /// What the bot's harness adds to its command line in a terminal beside
    /// its own options: its hooks, the daemon's tools, and the conversation
    /// to go on with. Returns the arguments and whether it resumes.
    pub(super) fn terminal_args(
        &self,
        config: &BotConfig,
        known: &harnesses::Terminal,
        coding: bool,
    ) -> io::Result<(Vec<String>, bool)> {
        let bot = config.id.as_str();
        // A harness of the person's own may report the way claude or codex does.
        let style = known
            .reply_hook
            .map(hook_name)
            .unwrap_or(config.harness.as_str());
        let runs = replies::Runs::Bot { coding };
        let mut args = replies::launch_args(&self.home, style, bot, &self.program, runs)?;
        if crate::config::is_known_harness(&config.harness) {
            args.extend(replies::tool_args(
                &self.home,
                &config.harness,
                bot,
                &self.program,
            )?);
        } else if let Some(option) = &known.mcp_config_option {
            let root = self.home.root().to_string_lossy().into_owned();
            let mut server = vec!["--home".to_owned(), root, "mcp".into(), bot.to_owned()];
            if known.reply_hook.is_none() {
                // Nothing reports its answers, so it hands them in with a tool.
                server.push("--reply".into());
            }
            let server = crate::harness::McpServer {
                name: "herdr".into(),
                command: self.program.clone(),
                args: server,
                env: Default::default(),
            };
            let path = self
                .home
                .state_dir()
                .join("harness")
                .join(format!("{bot}.mcp.json"));
            args.extend(terminal::mcp_args(option, &path, &server)?);
        }
        let handle = self.tracked(bot).handle;
        let resume = handle.map(|handle| terminal::resume_args(known, &handle));
        let resume = resume.filter(|resume| !resume.is_empty());
        let resumes = resume.is_some();
        args.extend(resume.unwrap_or_default());
        Ok((args, resumes))
    }

    /// A terminal was started for the bot.
    pub(super) fn terminal_started(&self, bot: &str, address: &str, resumes: bool) {
        // One that goes on with its conversation knows what was said, and
        // the first one of a bot has nothing to know.
        let said = self
            .store()
            .recent(bot, "")
            .is_ok_and(|said| !said.is_empty());
        self.track(bot, |tracked| {
            *tracked = Tracked {
                terminal: address.to_owned(),
                handle: tracked.handle.take(),
                redirect: tracked.redirect.take(),
                resuming: resumes,
                recall: said && !resumes,
                ..Tracked::default()
            };
        });
    }

    /// The bot has no terminal any more. One that was started to go on with a
    /// conversation and ended before it took anything may have ended for that:
    /// the next one begins anew.
    pub(super) fn terminal_gone(&self, bot: &str) {
        let turn = self.track(bot, |tracked| {
            if tracked.resuming {
                tracked.handle = None;
                tracked.resuming = false;
            }
            tracked.turn.take()
        });
        // Its terminal ended under the turn.
        if let Some(turn) = turn {
            let why = "the bot's terminal ended during this turn";
            self.turn_over(bot, &turn.message_id, Ending::Disconnected, Some(why));
            self.status_changed(bot, json!({ "status": "exited", "source": "tracked" }));
        }
    }

    // Looking

    /// Takes a look at the bot's terminal: what it is at, and whether a turn
    /// that the daemon follows is over. Never called with the store held.
    pub(super) fn look_at(
        &self,
        config: &BotConfig,
        known: &harnesses::Terminal,
        terminal: &Terminal,
    ) -> View {
        let bot = config.id.as_str();
        let Some(_looking) = Flushing::begin(&self.terminal_state.looking, bot) else {
            // Somebody else looks now. What they found last holds.
            let tracked = self.tracked(bot);
            return View {
                status: tracked.status.unwrap_or(terminal.status),
                source: source_of(&tracked, known, terminal.status),
                turn: tracked.turn.map(|turn| turn.message_id),
            };
        };
        let now = self.now();
        let hook = hooked(config, known);
        let times = self.options.terminal;
        let before = self.track(bot, |tracked| {
            if tracked.terminal != terminal.address {
                // Another terminal than it had: its program knows nothing of
                // the turn, nor of what was said, unless it is the first one.
                let replaced = !tracked.terminal.is_empty();
                *tracked = Tracked {
                    terminal: terminal.address.clone(),
                    handle: tracked.handle.take(),
                    recall: replaced,
                    ..Tracked::default()
                };
            }
            tracked.clone()
        });
        let silent = terminal.status == Status::Unknown && !hook;
        // What a silent program shows is all there is to go by. With a turn
        // under way, what scrolled off belongs to it.
        let screen = silent.then(|| {
            let lines = if before.turn.is_some() {
                HISTORY_LINES
            } else {
                0
            };
            let read = self.core.read(&terminal.address, lines);
            // A core that cannot read shows nothing, which stands still.
            read.map(|screen| screen.text).unwrap_or_default()
        });
        let ms = |time: Duration| time.as_millis() as u64;
        let (status, ended) = self.track(bot, |tracked| {
            tracked.silent = silent;
            let Some(screen) = &screen else {
                // It reports, or is a harness that will once it is up.
                tracked.still = None;
                let mut ended = None;
                if let Some(turn) = tracked
                    .turn
                    .as_mut()
                    .filter(|_| terminal.status != Status::Unknown)
                {
                    if terminal.status.ready() {
                        let since = *turn.idle_since_ms.get_or_insert(now);
                        let began = turn.seen_working
                            || now.saturating_sub(turn.began_ms) >= ms(times.start_grace);
                        if turn.replied {
                            ended = Some(Ended::Reply);
                        } else if began && now.saturating_sub(since) >= ms(times.reply_grace) {
                            ended = Some(Ended::Reported);
                        }
                    } else {
                        turn.seen_working = true;
                        turn.idle_since_ms = None;
                    }
                }
                return (terminal.status, ended);
            };
            let still = match &mut tracked.still {
                Some(still) => still.look(screen, now),
                None => {
                    tracked.still = Some(Still::new(screen, now));
                    0
                }
            };
            if let Some(turn) = &tracked.turn {
                let fresh = terminal::capture(
                    turn.before.as_deref().unwrap_or_default(),
                    screen,
                    &turn.typed,
                    None,
                );
                let shown = known
                    .ready
                    .as_deref()
                    .is_some_and(|pattern| terminal::ready(pattern, &fresh));
                let ended = if turn.replied {
                    Some(Ended::Reply)
                } else if shown {
                    Some(Ended::Ready)
                } else if still >= ms(times.turn_still) {
                    Some(Ended::Still)
                } else {
                    None
                };
                let status = if ended.is_some() {
                    Status::Idle
                } else {
                    Status::Working
                };
                return (status, ended);
            }
            if !tracked.ready {
                let shown = known
                    .ready
                    .as_deref()
                    .map(|pattern| terminal::ready(pattern, screen));
                tracked.ready = match shown {
                    Some(true) => true,
                    // A pattern that never fits must not keep it from its messages forever.
                    Some(false) => still >= 6 * ms(times.settle),
                    None => still >= ms(times.settle),
                };
                if tracked.ready && shown != Some(true) {
                    tracked.ended_by = Some(Ended::Still);
                } else if tracked.ready {
                    tracked.ended_by = Some(Ended::Ready);
                }
            }
            let status = if tracked.ready {
                Status::Idle
            } else {
                Status::Unknown
            };
            (status, None)
        });
        if let Some(how) = ended {
            self.close_turn(config, known, terminal, how, screen);
        }
        let tracked = self.track(bot, |tracked| {
            tracked.status = Some(status);
            tracked.clone()
        });
        let source = source_of(&tracked, known, terminal.status);
        self.terminal_status(config, terminal, status, source);
        View {
            status,
            source,
            turn: tracked.turn.map(|turn| turn.message_id),
        }
    }

    /// Says what the bot is at in its terminal to whoever follows its chat.
    /// While somebody does, and the bot is at something, also what its
    /// program says of its work: `kind`, `title`, `msg` and `progress`.
    fn terminal_status(&self, config: &BotConfig, terminal: &Terminal, status: Status, source: StatusSource) {
        let mut said = json!({ "status": status, "source": source });
        let at_work = matches!(status, Status::Working | Status::Blocked);
        if at_work && terminal.status != Status::Unknown && self.events.listened(LISTENING) {
            let record = self.core.get(&terminal.address).ok().flatten();
            let Report { kind, progress, title, msg, .. } = record.map(|record| record.report).unwrap_or_default();
            for (name, value) in [("kind", kind), ("title", title), ("msg", msg)] {
                if let Some(value) = value {
                    said[name] = json!(value);
                }
            }
            if let Some(progress) = progress {
                said["progress"] = json!(progress);
            }
        }
        self.status_changed(&config.id, said);
    }

    /// Ends the turn that the daemon follows in the bot's terminal. One that
    /// ends without an answer, in a harness that no hook reports for, leaves
    /// what the terminal showed after its input. `screen` is that terminal's
    /// screen with what scrolled off, if somebody read it already.
    fn close_turn(
        &self,
        config: &BotConfig,
        known: &harnesses::Terminal,
        terminal: &Terminal,
        how: Ended,
        screen: Option<String>,
    ) {
        let bot = config.id.as_str();
        let captures = !hooked(config, known) && !matches!(how, Ended::Reply | Ended::Stopped | Ended::Redirected);
        let waits = self.tracked(bot).turn.is_some_and(|turn| !turn.replied);
        let screen = match screen {
            Some(screen) => Some(screen),
            None if captures && waits => self
                .core
                .read(&terminal.address, HISTORY_LINES)
                .ok()
                .map(|screen| screen.text),
            None => None,
        };
        let turn = self.track(bot, |tracked| {
            tracked.ended_by = Some(how);
            tracked.still = None;
            // A silent program that ended a turn takes the next message.
            tracked.ready = true;
            tracked.turn.take()
        });
        let Some(turn) = turn else { return };
        if let Some(screen) = screen.filter(|_| captures && !turn.replied) {
            let text = terminal::capture(
                turn.before.as_deref().unwrap_or_default(),
                &screen,
                &turn.typed,
                known.ready.as_deref(),
            );
            if let Err(e) = self.screen_reply(config, &turn, text) {
                eprintln!(
                    "nightherd-botd: cannot note what the terminal of {bot} showed: {}",
                    e.message
                );
            }
        }
        // After its answer, so that the chat has both in that order.
        let ending = match how {
            Ended::Stopped => Ending::InterruptedByUser,
            Ended::Redirected => Ending::Redirected,
            _ if turn.failed => Ending::Failed,
            _ => Ending::Completed,
        };
        self.turn_over(bot, &turn.message_id, ending, None);
    }

    /// Records what a terminal showed as the answer of a turn that had none.
    /// It is marked as that, and so goes to nobody but the person by itself.
    fn screen_reply(
        &self,
        config: &BotConfig,
        turn: &TurnNow,
        text: String,
    ) -> Result<(), ServiceError> {
        let text = self.reply_tools(config, text);
        if text.trim().is_empty() {
            return Ok(());
        }
        let new = NewReply {
            id: None,
            text: replies::clipped(&text),
            failed: false,
            turn: Some(Turn {
                message_id: Some(turn.message_id.clone()),
                mixed: turn.mixed,
            }),
            by_routine: false,
            screen: true,
            shows: Default::default(),
            via: Some("screen"),
            room: None,
        };
        let mut store = self.store();
        // What a screen showed goes to nobody but the person, also in a room's turn.
        self.answered(&mut store, &config.id, new, false)?;
        Ok(())
    }

    /// The bot handed in an answer: the turn that the daemon follows ends with it.
    /// `failed`: its harness says that the turn ended in an error.
    pub(super) fn terminal_replied(&self, bot: &str, failed: bool) {
        self.track(bot, |tracked| {
            if let Some(turn) = tracked.turn.as_mut() {
                turn.replied = true;
                turn.failed |= failed;
            }
        });
    }

    /// Before the bot's terminal is typed to: what it shows, to find later
    /// what was written after. A turn still open there is closed first, with
    /// what it left. Not for a harness whose hook reports its answers.
    pub(super) fn before_input(
        &self,
        config: &BotConfig,
        known: &harnesses::Terminal,
        terminal: &Terminal,
    ) -> Option<String> {
        if hooked(config, known) {
            return None;
        }
        let screen = self
            .core
            .read(&terminal.address, HISTORY_LINES)
            .ok()
            .map(|screen| screen.text);
        if self.tracked(&config.id).turn.is_some() {
            self.close_turn(config, known, terminal, Ended::Reported, screen.clone());
        }
        screen
    }

    /// A message was typed into the bot's terminal. `steered` is whether it
    /// went into work under way, which goes on as the same turn.
    pub(super) fn turn_began(
        &self,
        bot: &str,
        terminal: &Terminal,
        message: &Message,
        typed: &str,
        before: Option<String>,
        steered: bool,
    ) {
        let now = self.now();
        let began = self.track(bot, |tracked| {
            tracked.recall = false;
            tracked.resuming = false;
            tracked.redirect = None;
            tracked.tool_chain = match message.kind {
                Kind::Tool => tracked.tool_chain + 1,
                _ => 0,
            };
            if let Some(turn) = tracked.turn.as_mut().filter(|_| steered) {
                // What it writes from here on comes after this input.
                turn.mixed = true;
                turn.typed = clip_end(typed, TYPED_BYTES);
                return false;
            }
            tracked.still = None;
            tracked.status = Some(Status::Working);
            tracked.turn = Some(TurnNow {
                message_id: message.message_id.clone(),
                began_ms: now,
                typed: clip_end(typed, TYPED_BYTES),
                replied: false,
                seen_working: terminal.status == Status::Working,
                idle_since_ms: None,
                mixed: false,
                failed: false,
                before,
            });
            true
        });
        if began {
            self.turn_starts(bot, &message.message_id);
            self.status_changed(bot, json!({ "status": Status::Working, "source": "tracked" }));
        }
    }

    /// The bot's terminal had to end to stop its work for this message of the
    /// person, or the message is not owed that word any more.
    pub(super) fn redirect_owed(&self, bot: &str, message_id: Option<&str>) {
        self.track(bot, |tracked| tracked.redirect = message_id.map(str::to_owned));
    }

    /// The message that the next terminal is to take first, as the one work was stopped for.
    pub(super) fn owed_redirect(&self, bot: &str) -> Option<String> {
        self.tracked(bot).redirect
    }

    /// The message that began the turn the daemon follows in the bot's terminal.
    /// The message that began the turn in the bot's terminal, if more was
    /// typed into that turn since.
    pub(super) fn terminal_mixed(&self, bot: &str) -> Option<String> {
        let turn = self.tracked(bot).turn.filter(|turn| turn.mixed)?;
        Some(turn.message_id)
    }

    pub(super) fn terminal_turn(&self, bot: &str) -> Option<String> {
        self.tracked(bot).turn.map(|turn| turn.message_id)
    }

    /// Whether the bot may be at work in its terminal, as far as the daemon
    /// knows without asking core.
    pub(super) fn terminal_works(&self, bot: &str) -> bool {
        if self.tracked(bot).turn.is_some() {
            return true;
        }
        let known = self.terminals.lock().unwrap();
        known.iter().any(|(address, terminal)| {
            !address.contains('/')
                && terminal.labels.get(BOT_LABEL).map(String::as_str) == Some(bot)
                && terminal.status == Some(Status::Working)
        })
    }

    /// Whether any bot's silent program is at a turn.
    pub(super) fn terminals_at_work(&self) -> bool {
        let all = self.terminal_state.tracked.lock().unwrap();
        all.values()
            .any(|tracked| tracked.silent && tracked.turn.is_some())
    }

    /// Looks at the terminals whose turns the daemon follows, so that their
    /// ends are found also while nothing waits for them.
    pub fn terminals_tend(&self) {
        let following: Vec<String> = {
            let all = self.terminal_state.tracked.lock().unwrap();
            all.iter()
                .filter(|(_, tracked)| tracked.turn.is_some())
                .map(|(bot, _)| bot.clone())
                .collect()
        };
        for bot in following {
            let Ok(config) = crate::registry::load(&self.home, &bot) else {
                continue;
            };
            if config.driver.is_some_and(Driver::structured) || self.flushing.taken(&bot) {
                continue;
            }
            match self.core.find(BOT_LABEL, &bot) {
                Ok(Some(terminal)) => {
                    drop(self.look_at(&config, &self.terminal_known(&config), &terminal))
                }
                Ok(None) => self.terminal_gone(&bot),
                Err(_) => {}
            }
        }
    }

    // What the person sees

    /// What `bot.status` says of the bot's terminal: core's word on it, what
    /// the daemon follows itself, and what the program says of its work.
    pub(super) fn terminal_json(&self, config: &BotConfig, terminal: &Terminal) -> Value {
        let known = self.terminal_known(config);
        let view = self.look_at(config, &known, terminal);
        let record = self.core.get(&terminal.address).ok().flatten();
        let report = record.map(|record| record.report).unwrap_or_default();
        let reports = terminal.status != Status::Unknown || report.reported;
        let tracked = self.tracked(&config.id);
        let mut json = json!({
            "address": terminal.address,
            "status": view.status,
            // What core says, which is nothing for a program that reports nothing.
            "reported_status": terminal.status,
            "source": view.source,
            "turn": view.turn,
            "handle": tracked.handle,
            "capabilities": terminal::capabilities(&known, reports, self.tool_access(config)),
        });
        let Report {
            kind,
            progress,
            title,
            msg,
            ..
        } = report;
        for (name, value) in [("kind", kind), ("title", title), ("msg", msg)] {
            if let Some(value) = value {
                json[name] = json!(value);
            }
        }
        if let Some(progress) = progress {
            json["progress"] = json!(progress);
        }
        json
    }

    /// The same as far as the daemon knows it without asking core, for lists:
    /// null for a bot without a terminal, or one that nothing is known of.
    pub(super) fn terminal_seen(&self, config: &BotConfig) -> Value {
        if config.driver.is_some_and(Driver::structured) {
            return Value::Null;
        }
        let tracked = self.tracked(&config.id);
        // What core's events said.
        let seen = {
            let known = self.terminals.lock().unwrap();
            let own = known.iter().find(|(address, terminal)| {
                !address.contains('/') && terminal.labels.get(BOT_LABEL) == Some(&config.id)
            });
            own.map(|(address, terminal)| (address.clone(), terminal.status))
        };
        let reported = seen
            .as_ref()
            .and_then(|(_, status)| *status)
            .filter(|status| *status != Status::Unknown);
        let address = seen
            .map(|(address, _)| address)
            .or(Some(tracked.terminal.clone()).filter(|address| !address.is_empty()));
        let Some(address) = address else {
            return Value::Null;
        };
        let followed = tracked
            .status
            .filter(|_| tracked.silent && tracked.terminal == address);
        let status = reported.or(followed);
        let source = match (reported, followed) {
            (Some(_), _) => Some(StatusSource::Reported),
            (None, Some(_)) => Some(source_of(
                &tracked,
                &self.terminal_known(config),
                Status::Unknown,
            )),
            (None, None) => None,
        };
        json!({
            "address": address, "status": status, "source": source,
            "turn": tracked.turn.as_ref().filter(|_| tracked.terminal == address).map(|turn| &turn.message_id),
        })
    }

    fn tool_access(&self, config: &BotConfig) -> ToolAccess {
        let known = self.harnesses().unwrap_or_default();
        match Reach::among(config, &known).access {
            Access::Mcp => ToolAccess::Mcp,
            Access::Cli => ToolAccess::Cli,
            Access::Blocks => ToolAccess::Blocks,
        }
    }

    // Input

    /// What is typed for a message: `text` itself, or, when that is too long
    /// to type, a line that names a file with it. The file is beside the
    /// terminal where core can put it, and else in a private folder of the
    /// daemon that the bot can read.
    pub(super) fn typed_for(
        &self,
        config: &BotConfig,
        terminal: &Terminal,
        message: &Message,
        text: String,
        mark: &str,
    ) -> io::Result<String> {
        if text.len() + mark.len() <= MAX_TEXT_BYTES {
            return Ok(text + mark);
        }
        let inbox = replies::inbox(&self.home, &config.id)?;
        create_private_dir(&inbox)?;
        self.sweep_inbox(&inbox);
        // The id is the caller's: only what is safe in a file's name is used of it.
        let name: String = message
            .message_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(64)
            .collect();
        let path = inbox.join(format!("{name}-{:x}.md", self.now()));
        write_atomic(&path, text.as_bytes())?;
        // claude may read its inbox without asking. Anywhere else the file is
        // put where core keeps files for the terminal, if this core can.
        let own = config.command.is_none()
            && self.terminal_known(config).reply_hook == Some(ReplyHook::Claude);
        let place = match own {
            true => path,
            false => self.core.put(&terminal.address, &path).unwrap_or(path),
        };
        Ok(terminal::file_instruction(&place) + mark)
    }

    /// Removes what nobody reads any more.
    fn sweep_inbox(&self, inbox: &std::path::Path) {
        let Ok(entries) = fs::read_dir(inbox) else {
            return;
        };
        for entry in entries.flatten() {
            let age = entry
                .metadata()
                .and_then(|file| file.modified())
                .ok()
                .and_then(|at| at.elapsed().ok());
            if age.is_some_and(|age| age > INBOX_KEPT) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// What a terminal that is new, while the conversation is not, is told
    /// before its next message.
    pub(super) fn terminal_recall(&self, bot: &str, except: &str) -> Option<String> {
        if !self.tracked(bot).recall {
            return None;
        }
        self.recalled(bot, except, "terminal")
    }

    // Stopping

    /// Stops the work in the bot's terminal, and returns once it has stopped:
    /// by the stop keys of its harness or core's own, and by ending the
    /// terminal when that does not help in time. `Idle` when nothing was
    /// under way, or the bot has no terminal.
    ///
    /// `redirect`: it is stopped for a message of the person, which is typed next.
    pub(super) fn stop_terminal(&self, config: &BotConfig, redirect: bool) -> Result<Stopped, ServiceError> {
        let Some(terminal) = self.find_terminal(&config.id)? else {
            self.terminal_gone(&config.id);
            return Ok(Stopped::Idle);
        };
        let known = self.terminal_known(config);
        let view = self.look_at(config, &known, &terminal);
        // Nothing under way: a program that says nothing may end altogether
        // when its stop key is pressed while it waits, so it is left alone.
        if view.status.ready() {
            return Ok(Stopped::Idle);
        }
        // Nobody can say what it is at, and the daemon gave it nothing to do:
        // a program that still starts, or a silent one that still settles.
        // A stop key would end it for nothing.
        if view.status == Status::Unknown && view.turn.is_none() {
            return Ok(Stopped::Idle);
        }
        let stopped = terminal::stop(
            &*self.core,
            &terminal.address,
            &known,
            self.options.terminal.stop,
        )?;
        let how = if redirect { Ended::Redirected } else { Ended::Stopped };
        self.close_turn(config, &known, &terminal, how, None);
        if stopped == Stopped::Killed {
            self.terminal_gone(&config.id);
        }
        Ok(stopped)
    }

    // Tools from blocks in an answer

    /// Runs the harmless tools that a bot in a terminal called from blocks in
    /// its answer, if the person let it, and queues what they returned as its
    /// next message. Returns the answer without the blocks.
    pub(super) fn reply_tools(&self, config: &BotConfig, text: String) -> String {
        if !config.reply_tools || config.driver.is_some_and(Driver::structured) {
            return text;
        }
        let (rest, calls) = terminal::blocks(&text);
        if calls.is_empty() {
            return text;
        }
        let bot = config.id.as_str();
        // A turn that was stopped starts nothing more.
        if self.turn_stopped(&self.store(), bot) {
            return rest;
        }
        let tracked = self.tracked(bot);
        let mut lines = Vec::new();
        for call in calls {
            let (tool, arguments) = match call {
                Ok(call) => call,
                Err(why) => {
                    lines.push(format!("- not run: {why}"));
                    continue;
                }
            };
            // A tool that needs approval goes through the safety review, as far
            // as that can decide without a card (see `block_reviewed`).
            let gated = if catalog::find(&tool).is_none() || tool == catalog::REPLY {
                Err("it cannot be called from an answer. Only tools that need no approval can".to_owned())
            } else if replies::in_blocks(&tool) {
                Ok(())
            } else {
                self.block_reviewed(config, &tool, &arguments)
            };
            let said = if let Err(why) = gated {
                Err(why)
            } else if tracked.tool_chain >= TOOL_CHAIN {
                Err(format!(
                    "{TOOL_CHAIN} turns in a row began with what tools returned; answer the person first"
                ))
            } else if tracked.terminal.is_empty() {
                Err("the bot has no terminal that the daemon knows".to_owned())
            } else {
                self.block_call(bot, &tracked.terminal, &tool, &arguments)
            };
            let said = said.unwrap_or_else(|why| format!("not run: {why}"));
            let said: String = match said.char_indices().nth(RESULT_CHARS) {
                Some((end, _)) => format!("{}…", &said[..end]),
                None => said,
            };
            lines.push(format!("- {tool}: {said}"));
        }
        let text = format!(
            "[nightherd] What the tools in your answer returned:\n\n{}",
            lines.join("\n")
        );
        let queued = {
            let mut store = self.store();
            let trail = store.trail(bot);
            let new = NewMessage {
                bot: bot.to_owned(),
                kind: Kind::Tool,
                from: HERDR.into(),
                text: clip_start(&text, MAX_TEXT_BYTES),
                message_id: None,
                client_id: None,
                trail: Some(trail),
                origin: None,
                hand_off: false,
            };
            store.enqueue(new, self.now())
        };
        if let Err(e) = queued {
            eprintln!("nightherd-botd: cannot tell {bot} what its tools returned: {e}");
        }
        rest
    }

    /// One call, as the bot: the request names its terminal as the caller, so
    /// it may do what the bot may, and no more.
    fn block_call(
        &self,
        bot: &str,
        terminal: &str,
        tool: &str,
        arguments: &Value,
    ) -> Result<String, String> {
        let request = catalog::request(tool, arguments, bot).ok_or("nobody knows this tool")?;
        let request = request.with("caller", terminal);
        let body = self
            .dispatch(&request, &Peer::Local)
            .map_err(|e| e.message)?;
        Ok(catalog::said(tool, &body, bot))
    }

    // What a bot asks in its terminal

    /// Bots whose program says that it waits for the person in its terminal,
    /// as entries of `approval.list`. `asked` is whether a bot was named:
    /// then core is asked, and else only what its events said is looked into.
    pub(super) fn terminal_approvals(&self, bots: &[String], asked: bool) -> Vec<Value> {
        let blocked: Vec<String> = match asked {
            true => bots.to_vec(),
            false => {
                let known = self.terminals.lock().unwrap();
                let waiting = known.iter().filter(|(address, terminal)| {
                    !address.contains('/') && terminal.status == Some(Status::Blocked)
                });
                let waiting =
                    waiting.filter_map(|(_, terminal)| terminal.labels.get(BOT_LABEL).cloned());
                waiting.filter(|bot| bots.contains(bot)).collect()
            }
        };
        let mut approvals = Vec::new();
        for bot in blocked {
            let Ok(config) = crate::registry::load(&self.home, &bot) else {
                continue;
            };
            if config.driver.is_some_and(Driver::structured) {
                continue;
            }
            let Ok(Some(terminal)) = self.core.find(BOT_LABEL, &bot) else {
                continue;
            };
            if terminal.status != Status::Blocked {
                continue;
            }
            let report = self
                .core
                .get(&terminal.address)
                .ok()
                .flatten()
                .map(|record| record.report)
                .unwrap_or_default();
            let keys = self.approval_keys(&config, &report).is_some();
            approvals.push(json!({
                "id": format!("{TERMINAL_APPROVAL}{bot}"), "bot": bot, "terminal": terminal.address,
                // What the program said that it waits for: permission, question or auth.
                "tool": report.kind.as_deref().unwrap_or("terminal"), "kind": report.kind, "reason": report.msg,
                "title": report.title, "args": null, "at": time::rfc3339(self.now()),
                // Whether `approval.decide` can answer it; if not, it is answered in the terminal.
                "keys": keys,
            }));
        }
        approvals
    }

    /// The keys that answer what the bot asks, where the registry has some
    /// and the program asks for leave to do something: a question or a
    /// sign-in is no matter of yes or no.
    fn approval_keys(
        &self,
        config: &BotConfig,
        report: &Report,
    ) -> Option<harnesses::ApprovalKeys> {
        let permission = report
            .kind
            .as_deref()
            .is_none_or(|kind| kind == "permission");
        self.terminal_known(config)
            .approval_keys
            .filter(|_| permission)
    }

    /// The person's answer to what a bot asks in its terminal, pressed there
    /// as keys. Only for a harness whose keys are known; anything else is
    /// answered in the terminal itself.
    pub(super) fn terminal_decide(&self, bot: &str, allow: bool) -> Reply {
        let config = crate::registry::load(&self.home, bot)?;
        let gone = || {
            ServiceError::new(
                "not_found",
                "nothing waits for this any more: its terminal asks nothing now",
            )
        };
        let terminal = self
            .find_terminal(bot)?
            .filter(|terminal| terminal.status == Status::Blocked)
            .ok_or_else(gone)?;
        let report = self
            .core
            .get(&terminal.address)?
            .map(|record| record.report)
            .unwrap_or_default();
        let Some(keys) = self.approval_keys(&config, &report) else {
            let error = format!(
                "nobody knows which keys answer {} in its terminal; answer it there, in {}",
                config.name, terminal.address
            );
            return Err(ServiceError::new("not_supported", error));
        };
        let pressed = if allow { &keys.allow } else { &keys.deny };
        self.core.keys(&terminal.address, pressed)?;
        let approval = json!({ "id": format!("{TERMINAL_APPROVAL}{bot}"), "bot": bot, "terminal": terminal.address, "kind": report.kind, "reason": report.msg });
        Ok(json!({ "approval": approval, "allowed": allow, "keys": pressed }))
    }
}

/// Where the status of a terminal comes from.
fn source_of(tracked: &Tracked, known: &harnesses::Terminal, reported: Status) -> StatusSource {
    if reported != Status::Unknown || !tracked.silent {
        return StatusSource::Reported;
    }
    match (&tracked.turn, tracked.ended_by) {
        // The daemon typed to it, so it knows that it works.
        (Some(_), _) => StatusSource::Tracked,
        (None, Some(Ended::Still)) => StatusSource::Inferred,
        (None, Some(_)) => StatusSource::Tracked,
        (None, None) if known.ready.is_some() => StatusSource::Tracked,
        (None, None) => StatusSource::Inferred,
    }
}

/// The start of a text, cut between characters.
fn clip_start(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_owned();
    }
    format!(
        "{}…",
        &text[..text.floor_char_boundary(most - '…'.len_utf8())]
    )
}
