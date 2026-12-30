//! Stopping a bot: its turn, its subagents, the runs of its routines, what
//! waits in its queue, and what it handed to other bots with all that those
//! started for it. What another bot does for itself goes on.
//!
//! The work tree (see `work`) says what was started from what. A stop first
//! marks everything it reaches, on record, and takes back what only waits.
//! From then on nothing new starts from that work and nothing it still says
//! goes anywhere. Then it ends what runs, and says what it could not confirm.
//! What was stopped stays stopped: a daemon that starts again finishes a stop
//! that was cut off, and begins none of that work anew.

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::thread;
use std::time::{Duration, Instant};

use super::cloud::SESSIONS;
use super::routines::run_key;
use super::{Flushing, Params, Reply, Service, ServiceError, USER};
use crate::config::Driver;
use crate::core::BOT_LABEL;
use crate::harness::Stopped;
use crate::registry;
use crate::rooms::delivery_prefix;
use crate::store::{Event, Kind, Message, State, Store, new_message_id};
use crate::tasks::TaskState;
use crate::timeline::{bot_conv, room_conv};
use crate::work::{self, State as WorkState};

/// What a message that was stopped says of itself.
const WHY: &str = "stopped";
/// How long the bot's own call of `stop_all` has to come back to it before
/// its turn is ended under it.
const ACK_WAIT: Duration = Duration::from_millis(300);
/// How often the tree is tidied.
const TIDY_MS: u64 = 5_000;

/// A stop that is on record, and has yet to end what runs.
pub(super) struct Marked {
    bot: String,
    /// Every piece of work it reaches.
    ids: Vec<String>,
    /// Subagents and coding jobs to end.
    tasks: Vec<String>,
    /// Bots whose turn is to end, if one of these messages began it. Of the
    /// bot itself: whatever it is at.
    turns: BTreeMap<String, Vec<String>>,
    /// Messages taken back before anybody read them.
    messages: usize,
    runs: usize,
}

impl Service {
    /// The message that began what the bot is at now, as far as the daemon
    /// gave it that. Takes nothing in and waits for nobody.
    pub(super) fn active_turn(&self, bot: &str) -> Option<String> {
        self.session_turn(bot).or_else(|| self.terminal_turn(bot))
    }

    /// What `bot` starts now is started from this: its turn, written down.
    /// Refused once that turn is stopped.
    pub(super) fn started_from(
        &self,
        store: &mut Store,
        bot: &str,
        active: Option<String>,
    ) -> Result<Option<String>, ServiceError> {
        let Some(message) = active else {
            return Ok(None);
        };
        let id = work::turn(bot, &message);
        if store.work.stopped(&id) {
            let why = format!(
                "{bot} was stopped: nothing new starts from the work that was under way. End your turn"
            );
            return Err(ServiceError::new("stopped", why));
        }
        let kind = store.get(bot, &message).map_or(work::Kind::Turn, kind_of);
        store.work.add(&id, kind, bot, None, self.now())?;
        Ok(Some(id))
    }

    /// Where what is started from `work` began: the conversation of the piece
    /// that its tree goes back to, and that piece. None for work that is not
    /// on record.
    pub(super) fn origin_of(&self, store: &Store, work: &str) -> Option<work::Origin> {
        let root = store.work.root(work)?;
        // What led to the root may be off the record by now: it says itself
        // where it came from.
        let known = match (work::turn_of(&root.id), work::task_of(&root.id)) {
            (Some((bot, message)), _) => {
                let message = store.get(bot, message);
                let carried = message.and_then(|m| Some((m.origin_conv.clone()?, m.work_tree.clone()?)));
                // What the person, or a bot, said in a room began there.
                let room = message.filter(|m| m.kind == Kind::Room).and_then(|m| m.client_id.as_deref());
                let room = room.and_then(|key| key.strip_prefix("room:")?.split_once(":msg:")).map(|(room, _)| room_conv(room));
                carried.or_else(|| Some((room?, root.id.clone())))
            }
            (_, Some(task)) => store.tasks.find(task).and_then(|task| Some((task.origin_conv.clone()?, task.work_tree.clone()?))),
            _ => None,
        };
        let (origin_conv, work_tree) = known.unwrap_or_else(|| (bot_conv(&root.bot), root.id.clone()));
        Some(work::Origin { origin_conv, work_tree })
    }

    /// Whether the bot's present turn was stopped: what it still says goes nowhere.
    pub(super) fn turn_stopped(&self, store: &Store, bot: &str) -> bool {
        let active = self.active_turn(bot);
        active.is_some_and(|message| store.work.stopped(&work::turn(bot, &message)))
    }

    /// What each bot is at.
    fn active_turns(&self) -> HashMap<String, Option<String>> {
        let bots = registry::list(&self.home).map(|(bots, _)| bots);
        let bots = bots.unwrap_or_default().into_iter();
        bots.map(|bot| (self.active_turn(&bot.id), bot.id))
            .map(|(turn, bot)| (bot, turn))
            .collect()
    }

    /// Whether there is anything of the bot's to stop.
    pub(super) fn has_work(&self, bot: &str) -> bool {
        if self.session_busy(bot) || self.terminal_works(bot) {
            return true;
        }
        let active = self.active_turns();
        let store = self.store();
        store.head(bot).is_some()
            || store.tasks.of(bot).any(|task| task.state.open())
            || store
                .routines
                .all_runs()
                .any(|run| run.bot == bot && run.state.open())
            || !handed(&store, bot, &active).is_empty()
    }

    /// Puts a stop of the bot on record: marks all that it reaches, takes back
    /// what waits, and ends the runs of its routines. Nothing new starts from
    /// that work afterwards.
    pub(super) fn mark_stop(&self, bot: &str) -> Result<Marked, ServiceError> {
        registry::load(&self.home, bot)?;
        // What it asked to be allowed of a connected app is not waited for either.
        self.connector_approvals_expire(bot);
        // From here on it is being stopped, and not yet stopped.
        self.tell(bot, "stopping", json!({}));
        let now = self.now();
        let active = self.active_turns();
        let mut store = self.store();
        // Where the stop begins: all that is the bot's own, and what it handed over.
        let mut roots: Vec<(String, work::Kind, String)> = Vec::new();
        let waits = |m: &&Message| matches!(m.state, State::Queued | State::Delivering);
        for message in store.messages(bot).iter().filter(waits) {
            let id = work::turn(bot, &message.message_id);
            roots.push((id, kind_of(message), bot.to_owned()));
        }
        if let Some(message) = active.get(bot).cloned().flatten() {
            let kind = store.get(bot, &message).map_or(work::Kind::Turn, kind_of);
            roots.push((work::turn(bot, &message), kind, bot.to_owned()));
        }
        for task in store.tasks.of(bot).filter(|task| task.state.open()) {
            roots.push((work::task(&task.id), work::Kind::Task, bot.to_owned()));
        }
        let runs = store.routines.all_runs();
        let runs: Vec<_> = runs
            .filter(|run| run.bot == bot && run.state.open())
            .cloned()
            .collect();
        for run in &runs {
            roots.push((work::run(&run.id), work::Kind::Run, bot.to_owned()));
            // By its key: a run that was cut off while it started has not noted the id.
            let key = Some(run_key(run));
            if let Some(message) = store.messages(bot).iter().rfind(|m| m.client_id == key) {
                let id = work::turn(bot, &message.message_id);
                roots.push((id, work::Kind::Turn, bot.to_owned()));
            }
            if let Some(task) = store.tasks.of(bot).find(|task| task.client_id == key) {
                roots.push((work::task(&task.id), work::Kind::Task, bot.to_owned()));
            }
        }
        for message in handed(&store, bot, &active) {
            let id = work::turn(&message.bot, &message.message_id);
            roots.push((id, work::Kind::Request, message.bot));
        }
        // Also what is over: it is on record only because something that
        // was started from it still goes on.
        let noted = store.work.all();
        let noted = noted.filter(|w| w.bot == bot && w.state != WorkState::Cancelled);
        let noted: Vec<_> = noted
            .map(|w| (w.id.clone(), w.kind, w.bot.clone()))
            .collect();
        roots.extend(noted);
        for (id, kind, of) in &roots {
            store.work.add(id, *kind, of, None, now)?;
        }
        let roots: Vec<String> = roots.into_iter().map(|(id, _, _)| id).collect();
        let ids = store.work.tree(&roots);
        let mut marked = self.halt(&mut store, &ids, bot, &active)?;
        // Whatever the bot itself is at, also what nobody here gave it.
        marked.turns.entry(bot.to_owned()).or_default();
        Ok(marked)
    }

    /// Marks these pieces of work as being stopped for `bot`, and ends what
    /// needs nobody's answer for that: messages that wait, and runs.
    fn halt(
        &self,
        store: &mut Store,
        ids: &[String],
        bot: &str,
        active: &HashMap<String, Option<String>>,
    ) -> Result<Marked, ServiceError> {
        let now = self.now();
        let mut marked = Marked {
            bot: bot.to_owned(),
            ids: Vec::new(),
            tasks: Vec::new(),
            turns: BTreeMap::new(),
            messages: 0,
            runs: 0,
        };
        for id in ids {
            let state = store.work.find(id).map(|work| work.state);
            if !matches!(state, Some(WorkState::Open | WorkState::Stopping)) {
                continue;
            }
            store.work.set(id, WorkState::Stopping, Some(bot), now)?;
            marked.ids.push(id.clone());
            if let Some((of, message)) = work::turn_of(id) {
                let known = store.get(of, message).map(|m| m.state);
                match known {
                    Some(State::Queued) => {
                        store.change(of, message, Event::Cancelled, now, |m| {
                            m.state = State::Cancelled;
                            m.next_attempt_ms = None;
                            m.last_error = Some(WHY.into());
                        })?;
                        marked.messages += 1;
                    }
                    Some(State::Delivering) => {
                        // It is being typed. Should that fail, it is not queued again.
                        store.change(of, message, Event::Revoked, now, |m| {
                            m.revoked = Some(WHY.into())
                        })?;
                    }
                    _ => {}
                }
                let runs = active
                    .get(of)
                    .is_some_and(|turn| turn.as_deref() == Some(message));
                if runs || known == Some(State::Delivering) {
                    let turns = marked.turns.entry(of.to_owned()).or_default();
                    turns.push(message.to_owned());
                }
            } else if let Some(task) = work::task_of(id) {
                if store.tasks.find(task).is_some_and(|task| task.state.open()) {
                    marked.tasks.push(task.to_owned());
                }
            } else if let Some(run) = work::run_of(id)
                && store.routines.run(run).is_ok_and(|run| run.state.open())
            {
                // Only this occurrence: the routine comes due again as it would.
                store.routines.skip_run(run, WHY, now)?;
                marked.runs += 1;
            }
        }
        Ok(marked)
    }

    /// Ends what a stop on record still has running, and returns once that is
    /// confirmed, or says what is not.
    pub(super) fn finish_stop(&self, marked: Marked) -> Value {
        let bot = marked.bot.as_str();
        let mut remaining = Vec::new();
        let (mut tasks, mut turns) = (0, 0);
        for id in &marked.tasks {
            let Some(task) = self.store().tasks.find(id).cloned() else {
                continue;
            };
            // Nothing here can end a session in the cloud.
            let cloud = task.cloud.as_ref().is_some_and(|cloud| cloud.begun);
            let how = match cloud {
                true => format!(
                    "its report is not waited for any more, but the session in the cloud may go on; end it at {SESSIONS}"
                ),
                false => WHY.into(),
            };
            let over = self.finish(id, TaskState::Stopped, None, Some(how), false);
            // Its session, which is stopped before this returns, or its terminal.
            let ended = over.and_then(|_| self.end_work(id));
            let why = match ended {
                Ok(()) if cloud => Some(format!(
                    "it runs in the cloud, where the daemon can stop nothing; end it at {SESSIONS}"
                )),
                Ok(()) => None,
                // `tend` ends its terminal once core is back, and its session at the next look.
                Err(e) if task.structured() => Some(format!("its session could not be ended: {}", e.message)),
                Err(e) => Some(format!("its terminal could not be ended: {}", e.message)),
            };
            match why {
                Some(why) => {
                    let kind = if cloud { "cloud_task" } else { "task" };
                    remaining.push(json!({ "kind": kind, "id": id, "bot": task.bot, "title": task.title, "why": why }));
                }
                None => tasks += 1,
            }
        }
        for (of, messages) in &marked.turns {
            // Of another bot only the turn that works for this one.
            let only = (of != bot).then_some(messages.as_slice());
            match self.stop_turn(of, only) {
                Ok(Stopped::Idle) => {}
                Ok(Stopped::Turn | Stopped::Killed) => turns += 1,
                Err(e) => {
                    remaining.push(json!({ "kind": "turn", "bot": of, "why": e.message }));
                }
            }
        }
        // Nothing of it runs any more, or it is said what does. Either way it is over for good.
        let now = self.now();
        {
            let mut store = self.store();
            for id in &marked.ids {
                if let Err(e) = store.work.set(id, WorkState::Cancelled, Some(bot), now) {
                    eprintln!("nightherd-botd: cannot note that {id} was stopped: {e}");
                }
            }
        }
        let report = json!({
            "bot": bot,
            "stopped": remaining.is_empty(),
            "turns": turns,
            "tasks": tasks,
            "runs": marked.runs,
            "messages": marked.messages,
            "remaining": remaining,
        });
        // Only now: everything is confirmed, or it is said what is not.
        self.tell(bot, "stopped", json!({ "report": report }));
        report
    }

    /// Stops what the bot is at and returns once it has stopped. With `only`,
    /// nothing is stopped unless one of these messages began it. A delivery
    /// under way ends first.
    pub(super) fn stop_turn(
        &self,
        bot: &str,
        only: Option<&[String]>,
    ) -> Result<Stopped, ServiceError> {
        let config = registry::load(&self.home, bot)?;
        self.connector_approvals_expire(bot);
        let deadline = Instant::now() + self.options.delivery_wait;
        let slot = Flushing::begin(&self.flushing, bot)
            .or_else(|| Flushing::wait(&self.flushing, bot, deadline));
        let Some(_slot) = slot else {
            let why = format!("a delivery to {bot} is still under way");
            return Err(ServiceError::new("busy", why));
        };
        let structured = config.driver.is_some_and(Driver::structured) || self.session_busy(bot);
        if let Some(only) = only {
            let theirs = match self.active_turn(bot) {
                Some(active) => only.contains(&active),
                // Handed to its session, which has yet to say that it works on it.
                None => {
                    let store = self.store();
                    let state = |id: &String| store.get(bot, id).map(|m| m.state);
                    structured && only.iter().any(|id| state(id) == Some(State::Delivering))
                }
            };
            if !theirs {
                return Ok(Stopped::Idle);
            }
        }
        match structured {
            true => self.interrupt_session(bot),
            false => self.stop_terminal(&config, false),
        }
    }

    /// Stops a bot altogether. The person may stop any bot, a bot only itself.
    pub(super) fn bot_stop(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        let owner = self.owner(&params)?;
        if let Some((label, own)) = &owner
            && (*label != BOT_LABEL || *own != bot)
        {
            let why = format!("{own} can only stop its own work, with stop_all");
            return Err(ServiceError::new("not_allowed", why));
        }
        let marked = self.mark_stop(&bot)?;
        // The bot asks from inside the turn that is to end. It gets its answer
        // first: ending the turn under the call would leave both waiting.
        let me = self.me.get().and_then(|me| me.upgrade());
        if let (Some(_), Some(me)) = (&owner, me) {
            thread::spawn(move || {
                thread::sleep(ACK_WAIT);
                let bot = marked.bot.clone();
                let report = me.finish_stop(marked);
                me.stop_notice(&bot, &report, "The bot stopped all of its work.");
            });
            return Ok(json!({ "bot": bot, "stopping": true }));
        }
        let report = self.finish_stop(marked);
        if owner.is_some() {
            self.stop_notice(&bot, &report, "The bot stopped all of its work.");
        }
        Ok(report)
    }

    /// Stops only what the bot is at now. What it started goes on, and what
    /// waits for it comes next.
    pub(super) fn bot_interrupt(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        self.person_only(&params)?;
        let bot = params.text("bot")?;
        let stopped = self.stop_turn(&bot, None)?;
        Ok(json!({ "bot": bot, "stopped": stopped }))
    }

    /// Stops the turn that a room's message began in a member, if it is at one.
    pub(super) fn interrupt_for_room(
        &self,
        bot: &str,
        room: &str,
    ) -> Result<Stopped, ServiceError> {
        let prefix = delivery_prefix(room);
        let from_room: Vec<String> = {
            let store = self.store();
            let of_room = |m: &&Message| {
                let key = m.client_id.as_ref();
                m.kind == Kind::Room && key.is_some_and(|key| key.starts_with(&prefix))
            };
            let messages = store.messages(bot).iter().filter(of_room);
            messages.map(|m| m.message_id.clone()).collect()
        };
        self.stop_turn(bot, Some(&from_room))
    }

    /// A message of the person that is nothing but a word to stop, to a bot
    /// with something to stop: it is kept on record, not given to the bot, and
    /// the bot is stopped. `None` for any other message.
    pub(super) fn stop_asked(&self, params: &Params) -> Result<Option<Value>, ServiceError> {
        let Some(text) = params.optional::<String>("text")? else {
            return Ok(None);
        };
        if !work::asks_to_stop(&text) {
            return Ok(None);
        }
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        if !self.has_work(&bot) {
            // Nothing to stop: it is a message like any other.
            return Ok(None);
        }
        let new = crate::store::NewMessage {
            bot: bot.clone(),
            kind: Kind::Message,
            from: USER.into(),
            text,
            message_id: params.optional("message_id")?,
            client_id: params.optional("client_id")?,
            trail: None,
            origin: None,
            hand_off: false,
        };
        let now = self.now();
        let (message, duplicate) = {
            let mut store = self.store();
            let (message, duplicate) = store.enqueue(new, now)?;
            if duplicate || message.state != State::Queued {
                (message, true)
            } else {
                let id = &message.message_id;
                let taken = store.change(&bot, id, Event::Cancelled, now, |m| {
                    m.state = State::Cancelled;
                    m.next_attempt_ms = None;
                    m.last_error = Some("taken as the word to stop, not given to the bot".into());
                })?;
                (taken, false)
            }
        };
        if duplicate {
            return Ok(Some(
                json!({ "message": message, "duplicate": true, "delivery": null }),
            ));
        }
        let report = self.finish_stop(self.mark_stop(&bot)?);
        self.stop_notice(&bot, &report, "You asked to stop.");
        Ok(Some(
            json!({ "message": message, "duplicate": false, "delivery": null, "stopped": report }),
        ))
    }

    /// Stops the bot and returns what to tell whoever asked for it.
    pub(super) fn stop_for(&self, bot: &str, asked: &str) -> Result<String, ServiceError> {
        let report = self.finish_stop(self.mark_stop(bot)?);
        self.stop_notice(bot, &report, asked);
        Ok(said(&report))
    }

    /// Says in the bot's chat how a stop went.
    pub(super) fn stop_notice(&self, bot: &str, report: &Value, asked: &str) {
        let now = self.now();
        let text = format!("{asked} {}", said(report));
        if let Err(e) = self.store().notice(bot, &new_message_id(now), &text, now) {
            eprintln!("nightherd-botd: cannot note in the chat of {bot} that it was stopped: {e}");
        }
    }

    /// After a start: a stop that was cut off is finished, so that nothing of
    /// it begins again. What ran in sessions ended with the daemon before.
    pub(super) fn stops_recover(&self) {
        let cut: Vec<(String, String)> = {
            let store = self.store();
            let stopping = store.work.all().filter(|w| w.state == WorkState::Stopping);
            stopping
                .map(|w| {
                    (
                        w.id.clone(),
                        w.stopped_by.clone().unwrap_or_else(|| w.bot.clone()),
                    )
                })
                .collect()
        };
        let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (id, bot) in cut {
            by.entry(bot).or_default().push(id);
        }
        for (bot, ids) in by {
            let marked = self.halt(&mut self.store(), &ids, &bot, &HashMap::new());
            match marked {
                Ok(mut marked) => {
                    // Its terminals are for the person to look at: nobody here
                    // knows any more what they were at.
                    marked.turns.clear();
                    let report = self.finish_stop(marked);
                    if report["stopped"] != true {
                        eprintln!(
                            "nightherd-botd: a stop of {bot} was cut off, and not all of it could be ended: {}",
                            report["remaining"]
                        );
                    }
                }
                Err(e) => eprintln!(
                    "nightherd-botd: cannot finish the stop of {bot}: {}",
                    e.message
                ),
            }
        }
    }

    /// Notes what came to its own end, and drops what nothing hangs on any more.
    pub fn work_tend(&self) {
        let now = self.now();
        let last = self
            .work_looked_ms
            .swap(now, std::sync::atomic::Ordering::Relaxed);
        if now.saturating_sub(last) < TIDY_MS {
            self.work_looked_ms
                .store(last, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let open: Vec<(String, String)> = {
            let store = self.store();
            let open = store.work.all().filter(|w| w.state == WorkState::Open);
            open.map(|w| (w.id.clone(), w.bot.clone())).collect()
        };
        // Before the store is held. A session that works without a turn has
        // one that nobody named yet.
        let mut at: HashMap<String, (Option<String>, bool)> = HashMap::new();
        for (_, bot) in &open {
            at.entry(bot.clone())
                .or_insert_with(|| (self.active_turn(bot), self.session_busy(bot)));
        }
        let mut store = self.store();
        for (id, bot) in open {
            let over = if let Some((of, message)) = work::turn_of(&id) {
                let (active, busy) = at.get(&bot).cloned().unwrap_or_default();
                match store.get(of, message).map(|m| m.state) {
                    Some(State::Queued | State::Delivering) => false,
                    Some(State::Delivered) => {
                        active.as_deref() != Some(message) && !(active.is_none() && busy)
                    }
                    _ => true,
                }
            } else if let Some(task) = work::task_of(&id) {
                !store.tasks.find(task).is_some_and(|task| task.state.open())
            } else if let Some(run) = work::run_of(&id) {
                !store.routines.run(run).is_ok_and(|run| run.state.open())
            } else {
                true
            };
            if over && let Err(e) = store.work.set(&id, WorkState::Done, None, now) {
                eprintln!("nightherd-botd: cannot note the end of {id}: {e}");
            }
        }
        if let Err(e) = store.work.prune(now) {
            eprintln!("nightherd-botd: cannot tidy the record of work: {e}");
        }
        drop(store);
        // Questions that also show where the work began say there how they ended.
        self.relayed_tend();
    }
}

/// What another bot handed over is a request; the rest is the bot's own turn.
fn kind_of(message: &Message) -> work::Kind {
    match message.kind {
        Kind::Dm | Kind::Question => work::Kind::Request,
        Kind::Room if message.from != USER => work::Kind::Request,
        _ => work::Kind::Turn,
    }
}

/// What `bot` gave other bots to do that is not over: it waits there, or
/// they are at it.
fn handed(store: &Store, bot: &str, active: &HashMap<String, Option<String>>) -> Vec<Message> {
    let mut found = Vec::new();
    for (other, turn) in active.iter().filter(|(other, _)| *other != bot) {
        let from_it = |m: &&Message| {
            m.from == bot && matches!(m.kind, Kind::Dm | Kind::Question | Kind::Room)
        };
        let open = |m: &&Message| {
            matches!(m.state, State::Queued | State::Delivering)
                || m.state == State::Delivered && turn.as_ref() == Some(&m.message_id)
        };
        let messages = store.messages(other).iter();
        found.extend(messages.filter(from_it).filter(open).cloned());
    }
    found
}

/// How a stop went, in words.
pub(super) fn said(report: &Value) -> String {
    let count = |key: &str, one: &str, many: &str| match report[key].as_u64().unwrap_or(0) {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let parts = [
        count("turns", "turn", "turns"),
        count("tasks", "background job", "background jobs"),
        count("runs", "routine run", "routine runs"),
        count("messages", "waiting message", "waiting messages"),
    ];
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    let done = match parts.is_empty() {
        true => "Nothing was running.".to_owned(),
        false => format!("Stopped: {}.", parts.join(", ")),
    };
    let remaining = report["remaining"].as_array().cloned().unwrap_or_default();
    if remaining.is_empty() {
        return done;
    }
    let left = remaining.iter().map(|left| {
        let what = match left["kind"].as_str() {
            Some("turn") => format!("the turn of {}", left["bot"].as_str().unwrap_or("a bot")),
            _ => format!("job {}", left["id"].as_str().unwrap_or_default()),
        };
        format!("{what} ({})", left["why"].as_str().unwrap_or_default())
    });
    format!(
        "{done} Not confirmed as stopped: {}.",
        left.collect::<Vec<_>>().join("; ")
    )
}
