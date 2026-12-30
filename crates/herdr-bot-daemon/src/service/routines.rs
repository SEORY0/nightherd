//! Routines: when they are due, what a run does, and how it ends.
//!
//! [`Service::routine_tick`] turns times into runs, [`Service::on_event`] does
//! so for what happens in core, and [`Service::step_run`] takes one run a step
//! further. The daemon calls all three. Each step follows from the records
//! alone, so nothing is lost or done twice when the daemon stops in between.

use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::channels::{Reported, for_the_person};
use super::choices::CHOICE;
use super::questions::QUESTION;
use super::sessions::APPROVAL;
use super::subagents::{GONE_MS, IDLE_MS, SILENT_MS};
use super::{Flushing, Params, Reply, Service, ServiceError, to_json};
use crate::audit;
use crate::config::{Autonomy, BotConfig, Driver, is_known_harness};
use crate::core::{BOT_LABEL, CoreEvent, DAEMON_LABEL, Seen, Status, TASK_LABEL, Terminal};
use crate::guard;
use crate::harness::SessionStatus;
use crate::process;
use crate::prompt::situation;
use crate::registry;
use crate::rooms::NewRoomMessage;
use crate::routines::{
    Cause, DELIVER_CHANNEL, DELIVER_DM, DELIVER_ORIGIN, DELIVER_ROOM, MAX_CONSECUTIVE_FAILURES, NOTHING_NEW, Outcome, Routine, RoutineOrigin, RoutineState,
    Run, RunState, TriggerMeta, says_nothing,
};
use crate::schedule::{self, Due, On, Trigger, When};
use crate::store::{Event, Kind, MAX_TEXT_BYTES, NewMessage, NewReply, State, Store, new_id, new_message_id};
use crate::tasks::{self, Task, TaskState};
use crate::time;
use crate::timeline::{Kind as EntryKind, NewEntry, bot_conv, room_conv};
use crate::triggers::{self, Debounce, EventInbox, InboxEvent, MAX_PAYLOAD_BYTES};

/// Checks run on the person's machine, without an agent.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CHECK_OUTPUT: usize = 4_000;
/// Of an answer, in the history. The transcript has all of it.
const MAX_ANSWER: usize = 4_000;
const RETRY_BASE_MS: u64 = 60_000;
const RETRY_MAX_MS: u64 = 15 * 60_000;
const BUSY_MS: u64 = 30_000;
/// Later than this nobody wants to be told.
const NOTICE_MS: u64 = 24 * 3_600_000;
/// A window that asks for notices does so every few seconds.
const WINDOW_MS: u64 = 30_000;
const NOTIFY_AGAIN_MS: u64 = 10 * 60_000;
/// After core went away, it is asked again so much later.
const WATCH_AGAIN_MS: u64 = 5_000;
const DEFAULT_RUNS: usize = 20;
/// What a person or a bot can say about a routine.
const SETTINGS: [&str; 16] = [
    "name", "prompt", "when", "time_zone", "check", "grace_s", "retries", "fresh", "quiet", "notify", "cooldown_s", "max_per_day",
    "expires_at", "max_runs", "deliver_to", "debounce_s",
];
/// What `routine.change` does with a routine.
const ACTIONS: [&str; 4] = ["update", "pause", "resume", "delete"];
/// Where stand-ins for the sources of events leave them, one JSON file each.
const DROP_DIR: &str = "drop";
/// Files taken from there in one look, and how long one can be.
const MAX_DROPS: usize = 200;
const MAX_DROP_BYTES: u64 = 2 * MAX_PAYLOAD_BYTES as u64;
/// The app whose connection the events of a source come from.
const SOURCE_APPS: [(&str, &str); 3] = [("slack", "slack"), ("github", "github"), ("mail", "gmail")];
const IN_A_RUN: &str = "a routine's run makes and changes no routines; say in your result what you would set up, and the person decides";

/// Taken while the system shows notices; no run or task has this id.
const NOTIFYING: &str = "notify";
const STILL_GOING: &str = "the last run is still going";

/// What is known of a terminal from core's events.
#[derive(Clone, Debug)]
pub(super) struct Known {
    pub(super) status: Option<Status>,
    pub(super) labels: BTreeMap<String, String>,
}

#[derive(Default)]
pub(super) struct Watching {
    under_way: bool,
    again_ms: u64,
}

/// What came from outside (see `triggers`): the inbox, opened when it is
/// first asked for, and the events that wait to begin a run together.
/// Neither is held while the store is waited for.
#[derive(Default)]
pub(super) struct Outside {
    inbox: Mutex<Option<EventInbox>>,
    gathered: Mutex<Debounce>,
}

/// Who makes or changes a routine.
enum Maker {
    Person,
    /// A bot, in a turn that the person began in this conversation.
    Bot(Option<RoutineOrigin>),
}

impl Service {
    // What a person or a bot asks for

    /// The person makes one, and it is on. So is one that a bot makes in a
    /// turn that the person began: they see a card of it where they asked,
    /// and can pause or delete it there. One with a check of its own, or
    /// that needs an app the bot does not have, waits for the person.
    pub(super) fn routine_create(&self, params: Params) -> Reply {
        let Some(owner) = self.owner(&params)? else {
            return self.routine_add(params, RoutineState::Active, Maker::Person);
        };
        let turn = self.in_persons_turn(&owner, "routine.create")?;
        if params.text("bot")? != owner.1 {
            return Err(ServiceError::new("not_allowed", format!("{} can only make routines of its own", owner.1)));
        }
        let config = registry::load(&self.home, &owner.1)?;
        let waits = self.needs_the_person(&params, &config)?;
        let state = if waits.is_some() { RoutineState::Proposed } else { RoutineState::Active };
        let origin = turn.conv.map(|conv| RoutineOrigin { conv, entry: turn.entry });
        let mut made = self.routine_add(params, state, Maker::Bot(origin))?;
        if let Some(why) = waits.filter(|_| made["routine"]["state"] == "proposed") {
            made["waits_for"] = json!(why);
        }
        Ok(made)
    }

    /// A bot makes one, for itself. It does nothing until the person accepts it.
    pub(super) fn routine_propose(&self, params: Params) -> Reply {
        match self.owner(&params)? {
            Some((TASK_LABEL, id)) if self.is_run(&id) => Err(self.refuse_in_run((TASK_LABEL, &id), "routine.propose")),
            Some((TASK_LABEL, _)) => Err(ServiceError::new("not_allowed", "a subagent cannot propose routines; say so in your report")),
            Some((_, own)) if params.text("bot")? != own => {
                Err(ServiceError::new("not_allowed", format!("{own} can only propose routines of its own")))
            }
            Some((label, own)) if self.turn_now(&own).1 => Err(self.refuse_in_run((label, &own), "routine.propose")),
            _ => self.routine_add(params, RoutineState::Proposed, Maker::Person),
        }
    }

    /// Whether a subagent is the run of a routine, or was started in one.
    fn is_run(&self, task: &str) -> bool {
        self.store().tasks.find(task).is_some_and(Task::in_routine)
    }

    fn refuse_in_run(&self, who: (&str, &str), op: &str) -> ServiceError {
        self.refused(who, op, IN_A_RUN);
        ServiceError::new("not_allowed", IN_A_RUN)
    }

    /// Before a bot makes or changes a routine: only in a turn that the
    /// person began themselves. Not in a routine's run, not for what
    /// somebody outside wrote, and not for another bot.
    fn in_persons_turn(&self, owner: &(&'static str, String), op: &str) -> Result<super::memory::Turn, ServiceError> {
        let (label, id) = (owner.0, owner.1.as_str());
        if label == TASK_LABEL {
            if self.is_run(id) {
                return Err(self.refuse_in_run((label, id), op));
            }
            let why = "a subagent makes and changes no routines; say so in your report";
            self.refused((label, id), op, why);
            return Err(ServiceError::new("not_allowed", why));
        }
        let (turn, routine) = self.turn_now(id);
        let why = if routine {
            IN_A_RUN
        } else if turn.outside {
            "this turn began with a message from outside, and what is written there makes and changes no routines; tell the person what \
             you would set up"
        } else if !turn.person {
            "a routine is made or changed only in a turn that the person began themselves, not for another bot or a note of \
             Nightherd's; tell the person what you would set up"
        } else {
            return Ok(turn);
        };
        self.refused((label, id), op, why);
        Err(ServiceError::new("not_allowed", why))
    }

    /// Why a routine that a bot makes waits for the person, if it does: it
    /// runs a script of its own, or needs an app that is not the bot's yet.
    fn needs_the_person(&self, params: &Params, config: &BotConfig) -> Result<Option<String>, ServiceError> {
        if params.optional::<String>("check")?.is_some_and(|check| !check.trim().is_empty()) {
            return Ok(Some("it runs a shell script of its own as a check".into()));
        }
        let mut apps = params.optional::<Vec<String>>("apps")?.unwrap_or_default();
        let zone = schedule::zone(&params.optional::<String>("time_zone")?.unwrap_or_else(schedule::local_zone_name))?;
        if let When::External(trigger) = When::parse(&schedule::resolve_once(&params.text("when")?, self.now(), &zone)?)? {
            apps.extend(source_app(&trigger.source).map(str::to_owned));
        }
        let missing = apps.iter().find(|app| !config.plugins.contains(app));
        Ok(missing.map(|app| format!("it needs the app {app:?}, which is not turned on for {}", config.id)))
    }

    fn routine_add(&self, params: Params, state: RoutineState, maker: Maker) -> Reply {
        params.only(&[&SETTINGS[..], &["bot", "client_id", "apps", "caller"]].concat())?;
        let bot = params.text("bot")?;
        let config = registry::load(&self.home, &bot)?;
        let time_zone = params.optional::<String>("time_zone")?.unwrap_or_else(schedule::local_zone_name);
        // Checked here too, for the defaults that depend on it. A single time
        // is written out first: "in 20m" counts from now.
        let when = schedule::resolve_once(&params.text("when")?, self.now(), &schedule::zone(&time_zone)?)?;
        let parsed = When::parse(&when)?;
        let (event, external) = (matches!(parsed, When::Event(_)), matches!(parsed, When::External(_)));
        let mut routine = Routine {
            id: String::new(),
            client_id: params.optional("client_id")?,
            bot,
            name: String::new(),
            prompt: params.text("prompt")?,
            when,
            time_zone,
            check: None,
            grace_s: 3_600,
            retries: 1,
            // By itself, and silent while nothing is new, unless said otherwise.
            fresh: true,
            quiet: true,
            notify: true,
            cooldown_s: if event { 300 } else if external { 60 } else { 0 },
            max_per_day: if event { 20 } else if external { 50 } else { 300 },
            state,
            since_ms: 0,
            day: None,
            day_runs: 0,
            told: false,
            trigger: None,
            origin: match &maker {
                Maker::Bot(origin) => origin.clone(),
                Maker::Person => None,
            },
            deliver_to: None,
            expires_at: None,
            max_runs: None,
            total_runs: 0,
            consecutive_failures: 0,
            last_report: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        self.apply(&mut routine, &params)?;
        self.room_is_there(&params)?;
        // A bot that cannot run beside itself keeps its routines in its own
        // session, unless a session of its own was asked for.
        if !params.has("fresh") && self.fresh_driver(&config).is_err() {
            routine.fresh = false;
        }
        self.runs_alone(&routine, &config)?;
        // It is about what comes from now on.
        self.follows_the_newest(&mut routine);
        let actor = self.actor(&params);
        let (routine, duplicate, json) = {
            let mut store = self.store();
            let (routine, duplicate) = store.routines.add(routine, self.now())?;
            let json = self.routine_json(&store, &routine)?;
            (routine, duplicate, json)
        };
        if !duplicate {
            let outcome = if routine.state == RoutineState::Proposed { "proposed" } else { "created" };
            self.audited(&actor, Some(&routine.bot), "routine", described(&routine), outcome);
            if matches!(maker, Maker::Bot(_)) {
                self.routine_card(&routine, &json, true);
            }
        }
        Ok(json!({ "routine": json, "duplicate": duplicate }))
    }

    pub(super) fn routine_list(&self, params: Params) -> Reply {
        params.only(&["bot"])?;
        let bot = params.optional::<String>("bot")?;
        if let Some(bot) = &bot {
            registry::load(&self.home, bot)?;
        }
        let store = self.store();
        let routines = store.routines.all().filter(|r| bot.as_ref().is_none_or(|bot| *bot == r.bot));
        let routines = routines.map(|r| self.routine_json(&store, r)).collect::<Result<Vec<_>, _>>()?;
        Ok(json!({ "routines": routines }))
    }

    /// With its runs, newest first.
    pub(super) fn routine_show(&self, params: Params) -> Reply {
        params.only(&["id", "limit"])?;
        let store = self.store();
        let routine = store.routines.get(&params.text("id")?)?;
        let limit = params.optional("limit")?.unwrap_or(DEFAULT_RUNS);
        let runs = store.routines.runs(&routine.id).iter().rev().take(limit).map(run_json);
        Ok(json!({ "routine": self.routine_json(&store, routine)?, "runs": runs.collect::<Result<Vec<_>, _>>()? }))
    }

    /// Fields left out stay; an empty check removes it.
    pub(super) fn routine_update(&self, params: Params) -> Reply {
        params.only(&[&SETTINGS[..], &["id", "caller"]].concat())?;
        self.person_only(&params)?;
        self.routine_edit(&params.text("id")?, &params, audit::PERSON)
    }

    /// Pauses, resumes, edits or deletes a routine: `action`, or an edit
    /// when there is none. The person may do all of it. A bot may do it to
    /// its own routines in a turn that the person began, except for the
    /// shell check, which is the person's to set.
    pub(super) fn routine_change(&self, params: Params) -> Reply {
        params.only(&[&SETTINGS[..], &["id", "action", "caller"]].concat())?;
        let id = params.text("id")?;
        let action = params.optional::<String>("action")?.unwrap_or_else(|| "update".into());
        if !ACTIONS.contains(&action.as_str()) {
            return Err(ServiceError::new("invalid", format!("a routine can be changed with {}, not with {action:?}", ACTIONS.join(", "))));
        }
        let given = SETTINGS.iter().any(|setting| params.has(setting));
        if action != "update" && given {
            return Err(ServiceError::new("invalid", format!("{action} takes no settings; change them with update")));
        }
        if action == "update" && !given {
            return Err(ServiceError::new("invalid", "say what to change, or an action: pause, resume or delete"));
        }
        let owner = self.owner(&params)?;
        if let Some(owner) = &owner {
            self.in_persons_turn(owner, "routine.change")?;
            let refuse = |why: String| {
                self.refused((owner.0, &owner.1), "routine.change", &why);
                Err(ServiceError::new("not_allowed", why))
            };
            let known = self.store().routines.get(&id)?.clone();
            if known.bot != owner.1 {
                return refuse(format!("only {} or the person can change it", known.bot));
            }
            if params.has("check") {
                return refuse("only the person sets or changes the shell check of a routine; ask them".into());
            }
            if action == "resume" && known.state == RoutineState::Proposed {
                return refuse("it waits for the person to accept it".into());
            }
            // What it would follow must be the bot's to read already.
            if params.has("when") {
                let zone = schedule::zone(&params.optional::<String>("time_zone")?.unwrap_or(known.time_zone))?;
                let when = When::parse(&schedule::resolve_once(&params.text("when")?, self.now(), &zone)?)?;
                let config = registry::load(&self.home, &owner.1)?;
                let app = match &when {
                    When::External(trigger) => source_app(&trigger.source).filter(|app| !config.plugins.iter().any(|on| on == app)),
                    _ => None,
                };
                if let Some(app) = app {
                    return refuse(format!("it would need the app {app:?}, which is not turned on for {}; ask the person", owner.1));
                }
            }
        }
        let actor = self.actor(&params);
        match action.as_str() {
            "pause" => self.routine_paused(&id, &actor),
            "resume" => self.routine_resumed(&id, &actor),
            "delete" => self.routine_deleted(&id, &actor),
            _ => self.routine_edit(&id, &params, &actor),
        }
    }

    fn routine_edit(&self, id: &str, params: &Params, actor: &str) -> Reply {
        self.room_is_there(params)?;
        let changed = self.routine_alter(id, |known, now| {
            let mut routine = known.clone();
            self.apply(&mut routine, params)?;
            self.runs_alone(&routine, &registry::load(&self.home, &routine.bot)?)?;
            if (&routine.when, &routine.time_zone) != (&known.when, &known.time_zone) {
                routine.since_ms = now;
                // What was gathered was for what it followed before.
                self.outside.gathered.lock().unwrap().forget(id);
                if routine.trigger.as_ref().map(|t| &t.source) != known.trigger.as_ref().map(|t| &t.source) {
                    self.follows_the_newest(&mut routine);
                }
            }
            // One that got more runs or more time goes on.
            let bounds = |routine: &Routine| (routine.max_runs, routine.expires_at.clone(), routine.when.clone());
            if routine.state == RoutineState::Completed && !routine.over(now) && bounds(&routine) != bounds(known) {
                routine.state = RoutineState::Active;
                routine.since_ms = now;
            }
            Ok(routine)
        })?;
        let routine = &changed["routine"];
        let word = |key: &str| routine[key].as_str().unwrap_or_default();
        self.audited(actor, routine["bot"].as_str(), "routine", format!("{} ({}): {}", word("name"), word("id"), word("when")), "changed");
        Ok(changed)
    }

    /// Accepts what a bot proposed.
    pub(super) fn routine_approve(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let accepted = self.routine_alter(&params.text("id")?, |routine, now| match routine.state {
            RoutineState::Proposed => {
                let mut routine = Routine { state: RoutineState::Active, since_ms: now, told: true, ..routine.clone() };
                // A single time that was said as "in 20m" counts from when it was proposed.
                self.follows_the_newest(&mut routine);
                Ok(routine)
            }
            _ => Err(ServiceError::new("conflict", "it is accepted already")),
        })?;
        let routine = &accepted["routine"];
        let word = |key: &str| routine[key].as_str().unwrap_or_default();
        self.audited(audit::PERSON, routine["bot"].as_str(), "routine", format!("{} ({}): {}", word("name"), word("id"), word("when")), "created");
        Ok(accepted)
    }

    pub(super) fn routine_resume(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        self.routine_resumed(&params.text("id")?, audit::PERSON)
    }

    fn routine_resumed(&self, id: &str, actor: &str) -> Reply {
        let mut turned_on = false;
        let resumed = self.routine_alter(id, |routine, now| match routine.state {
            RoutineState::Proposed => Err(ServiceError::new("conflict", "it waits to be accepted; approve it")),
            RoutineState::Completed => Err(ServiceError::new("conflict", "it is over: it had its runs, or its time passed")),
            RoutineState::Active => Ok(routine.clone()),
            // What came meanwhile is not made up for, and what failed before no longer counts.
            RoutineState::Paused => {
                turned_on = true;
                let mut routine = Routine { state: RoutineState::Active, since_ms: now, consecutive_failures: 0, ..routine.clone() };
                if let Some(trigger) = &mut routine.trigger {
                    trigger.cursor = None;
                }
                self.follows_the_newest(&mut routine);
                Ok(routine)
            }
        })?;
        if turned_on {
            let routine = &resumed["routine"];
            let word = |key: &str| routine[key].as_str().unwrap_or_default();
            self.audited(actor, routine["bot"].as_str(), "routine", format!("{} ({})", word("name"), word("id")), "resumed");
        }
        Ok(resumed)
    }

    /// Also by the bot itself, for its own, as with `routine.change`: only
    /// in a turn that the person began. Not in a routine's run, not for
    /// what somebody outside wrote, and not for another bot.
    pub(super) fn routine_pause(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        let id = params.text("id")?;
        if let Some(owner) = self.owner(&params)? {
            self.in_persons_turn(&owner, "routine.pause")?;
            let bot = self.store().routines.get(&id)?.bot.clone();
            if owner.1 != bot {
                let why = format!("only {bot} or the person can pause it");
                self.refused((owner.0, &owner.1), "routine.pause", &why);
                return Err(ServiceError::new("not_allowed", why));
            }
        }
        self.routine_paused(&id, &self.actor(&params))
    }

    fn routine_paused(&self, id: &str, actor: &str) -> Reply {
        let mut turned_off = false;
        let paused = self.routine_alter(id, |routine, _| match routine.state {
            RoutineState::Proposed => Err(ServiceError::new("conflict", "it is not on yet")),
            RoutineState::Completed => Err(ServiceError::new("conflict", "it is over already")),
            state => {
                turned_off = state == RoutineState::Active;
                Ok(Routine { state: RoutineState::Paused, ..routine.clone() })
            }
        })?;
        self.outside.gathered.lock().unwrap().forget(id);
        if turned_off {
            let routine = &paused["routine"];
            let word = |key: &str| routine[key].as_str().unwrap_or_default();
            self.audited(actor, routine["bot"].as_str(), "routine", format!("{} ({})", word("name"), word("id")), "paused");
        }
        Ok(paused)
    }

    /// Changes a routine as `change` says, and shows it so where it was made.
    fn routine_alter(&self, id: &str, change: impl FnOnce(&Routine, u64) -> Result<Routine, ServiceError>) -> Reply {
        let now = self.now();
        let (routine, json) = {
            let mut store = self.store();
            let changed = change(store.routines.get(id)?, now)?;
            let routine = store.routines.change(id, now, |routine| *routine = changed)?;
            let json = self.routine_json(&store, &routine)?;
            (routine, json)
        };
        self.routine_card(&routine, &json, false);
        Ok(json!({ "routine": json }))
    }

    /// Also turns down a proposal. What it has under way is taken back.
    pub(super) fn routine_delete(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        self.routine_deleted(&params.text("id")?, audit::PERSON)
    }

    fn routine_deleted(&self, id: &str, actor: &str) -> Reply {
        self.stop_runs(id, "the routine was deleted")?;
        let known = self.store().routines.find(id).cloned();
        self.store().routines.delete(id, self.now())?;
        self.outside.gathered.lock().unwrap().forget(id);
        if let Some(routine) = known {
            self.audited(actor, Some(&routine.bot), "routine", format!("{} ({id})", routine.name), "deleted");
            // Its card stays, and says that it is gone.
            let (conv, entry) = card_place(&routine);
            if let Ok(Some(shown)) = self.timeline.get(&conv, &entry) {
                let mut body = shown.body;
                body["state"] = json!("deleted");
                body["actions"] = json!([]);
                body["text"] = json!(format!("Routine \"{}\": deleted", routine.name));
                body["next_at"] = Value::Null;
                if let Err(e) = self.timeline.update(&conv, &entry, body, &self.at()) {
                    eprintln!("nightherd-botd: cannot change the card of routine {id}: {e}");
                }
            }
        }
        Ok(json!({ "deleted": id }))
    }

    /// Shows a routine that a bot made in the conversation where it was
    /// asked for: what it is called, when it runs, where its reports go, and
    /// what the person can do about it there. `new` makes the card; without
    /// it only a card that is there is brought up to date.
    fn routine_card(&self, routine: &Routine, json: &Value, new: bool) {
        let (conv, entry) = card_place(routine);
        let state = json["state"].as_str().unwrap_or_default();
        let actions: &[&str] = match routine.state {
            RoutineState::Proposed => &["approve", "delete"],
            RoutineState::Active => &["pause", "delete"],
            RoutineState::Paused => &["resume", "delete"],
            RoutineState::Completed => &["delete"],
        };
        let mut body = json!({
            "type": "routine", "routine": routine.id, "bot": routine.bot, "name": routine.name, "when": routine.when,
            "time_zone": routine.time_zone, "state": state, "quiet": routine.quiet, "fresh": routine.fresh,
            "deliver_to": routine.deliver_to.as_deref().unwrap_or(DELIVER_DM), "actions": actions,
            // A line for a window that knows nothing of this card.
            "text": format!("Routine \"{}\" ({}): {state}", routine.name, routine.when),
        });
        // A change replaces the keys it names: what is no longer so is said as nothing.
        for key in ["next_at", "expires_at", "max_runs", "runs_left", "trigger", "warning"] {
            body[key] = json[key].clone();
        }
        body["check"] = json!(routine.check.is_some());
        match self.timeline.get(&conv, &entry) {
            Ok(Some(known)) if known.body == body => {}
            Ok(Some(_)) => {
                if let Err(e) = self.timeline.update(&conv, &entry, body, &self.at()) {
                    eprintln!("nightherd-botd: cannot change the card of routine {}: {e}", routine.id);
                }
            }
            Ok(None) if new => {
                if let Some(body) = body.as_object_mut() {
                    body.retain(|_, value| !value.is_null());
                }
                let turn = routine.origin.as_ref().and_then(|origin| origin.entry.as_deref()).and_then(|entry| entry.strip_prefix("m-"));
                let new = NewEntry {
                    id: Some(entry),
                    author: "system".into(),
                    kind: EntryKind::System,
                    turn: turn.map(str::to_owned).filter(|_| conv == bot_conv(&routine.bot)),
                    reply_to: None,
                    body,
                };
                self.chat_add_to(&conv, new);
            }
            Ok(None) => {}
            Err(e) => eprintln!("nightherd-botd: cannot show routine {} in {conv}: {e}", routine.id),
        }
    }

    // What comes from outside

    /// What a routine can follow, and which of the apps that events come
    /// from are turned on for `bot`.
    pub(super) fn trigger_list(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        let bot = match (self.owner(&params)?, params.optional::<String>("bot")?) {
            (Some((TASK_LABEL, _)), _) => return Err(ServiceError::new("not_allowed", "a subagent has no routines")),
            (Some((_, own)), named) if named.as_ref().is_some_and(|named| *named != own) => {
                return Err(ServiceError::new("not_allowed", format!("{own} can only look at its own")));
            }
            (Some((_, own)), _) => Some(own),
            (None, named) => named,
        };
        let on = match &bot {
            Some(bot) => Some(registry::load(&self.home, bot)?.plugins),
            None => None,
        };
        let connected = |app: &str| self.plugins().load(app).is_ok_and(|plugin| plugin.usable());
        let mut triggers = triggers::available_triggers();
        for trigger in &mut triggers {
            let Some(app) = trigger["source"].as_str().and_then(source_app) else { continue };
            trigger["app"] = json!(app);
            trigger["connected"] = json!(connected(app));
            if let Some(on) = &on {
                trigger["enabled"] = json!(on.iter().any(|known| known == app));
            }
        }
        let apps: Vec<Value> = SOURCE_APPS
            .iter()
            .map(|(source, app)| {
                let enabled = on.as_ref().map(|on| on.iter().any(|known| known == app));
                json!({ "source": source, "app": app, "connected": connected(app), "enabled": enabled })
            })
            .collect();
        Ok(json!({ "triggers": triggers, "bot": bot, "connectors": apps, "enabled": on }))
    }

    /// Something happened outside, as its source or a stand-in for it says:
    /// it is recorded once, and gathered for the routines that wait for it.
    /// The person's, and the daemon's own: no bot says what happened outside.
    pub(super) fn trigger_emit(&self, params: Params) -> Reply {
        params.only(&["source", "event", "ext_id", "payload", "caller"])?;
        self.person_only(&params)?;
        let source = params.text("source")?;
        let event = params.optional::<String>("event")?.unwrap_or_else(|| schedule::WEBHOOK_EVENT.to_owned());
        let payload = params.optional::<Value>("payload")?.unwrap_or_else(|| json!({}));
        let (recorded, routines) = self.take_event(&source, &event, params.optional("ext_id")?, payload)?;
        Ok(match recorded {
            Some(event) => json!({ "event": event, "duplicate": false, "routines": routines }),
            None => json!({ "duplicate": true, "routines": [] }),
        })
    }

    /// Records an event, unless its source told it before, and gathers it
    /// for each routine it fits. Returns it, and those routines.
    pub(super) fn take_event(&self, source: &str, event: &str, ext_id: Option<String>, payload: Value) -> Result<(Option<InboxEvent>, Vec<String>), ServiceError> {
        if !payload.is_object() {
            return Err(ServiceError::new("invalid", "what an event carries is a JSON object"));
        }
        let now = self.now();
        // One that its source gave no id is never the same as another.
        let ext_id = ext_id.unwrap_or_else(|| new_id('x', now));
        let recorded = self.with_inbox(|inbox| inbox.record_at(source, event, &ext_id, payload, now))?;
        let Some(event) = recorded else {
            return Ok((None, Vec::new()));
        };
        let following: Vec<Routine> = {
            let store = self.store();
            store.routines.all().filter(|r| r.state == RoutineState::Active && r.trigger.is_some() && !r.over(now)).cloned().collect()
        };
        let mut fits = Vec::new();
        let mut gathered = self.outside.gathered.lock().unwrap();
        for routine in following {
            if let Ok(When::External(trigger)) = When::parse(&routine.when)
                && triggers::matches(&trigger, &event)
            {
                gathered.push(&routine.id, event.clone(), now);
                fits.push(routine.id);
            }
        }
        Ok((Some(event), fits))
    }

    fn with_inbox<T>(&self, ask: impl FnOnce(&mut EventInbox) -> std::io::Result<T>) -> Result<T, ServiceError> {
        let mut inbox = self.outside.inbox.lock().unwrap();
        if inbox.is_none() {
            *inbox = Some(EventInbox::open(self.home.state_dir().join("inbox"))?);
        }
        Ok(ask(inbox.as_mut().expect("it was just opened"))?)
    }

    /// A routine that follows events from outside begins after the newest
    /// that is there, unless it has a place already: it is about what comes.
    fn follows_the_newest(&self, routine: &mut Routine) {
        let zone = schedule::zone(&routine.time_zone);
        let when = zone.and_then(|zone| schedule::resolve_once(&routine.when, self.now(), &zone)).and_then(|when| When::parse(&when));
        let Ok(When::External(trigger)) = when else { return };
        let known = routine.trigger.take().filter(|known| known.source == trigger.source);
        let mut meta = TriggerMeta { ..TriggerMeta::of(&trigger) };
        if let Some(known) = known {
            (meta.cursor, meta.debounce_s) = (known.cursor, known.debounce_s);
        }
        if meta.cursor.is_none() {
            meta.cursor = self.with_inbox(|inbox| inbox.newest(&trigger.source)).ok().flatten();
        }
        routine.trigger = Some(meta);
    }

    /// Takes in what stand-ins for the sources left in the inbox's `drop`
    /// folder: one JSON file per event, `{ source, event, ext_id, payload }`.
    /// A file is gone once it was read; one that is no event is kept beside,
    /// under a name that is not looked at again.
    fn take_drops(&self) {
        let dir = self.home.state_dir().join("inbox").join(DROP_DIR);
        let Ok(files) = std::fs::read_dir(&dir) else { return };
        let mut paths: Vec<PathBuf> = files.filter_map(|file| Some(file.ok()?.path())).collect();
        paths.retain(|path| path.extension().is_some_and(|extension| extension == "json"));
        paths.sort();
        for path in paths.into_iter().take(MAX_DROPS) {
            let taken = (|| -> Result<(), ServiceError> {
                if std::fs::metadata(&path)?.len() > MAX_DROP_BYTES {
                    return Err(ServiceError::new("invalid", "it is too long for an event"));
                }
                let dropped: Value = serde_json::from_slice(&std::fs::read(&path)?).map_err(|e| ServiceError::new("invalid", e.to_string()))?;
                let word = |key: &str| dropped[key].as_str().map(str::to_owned);
                let source = word("source").ok_or_else(|| ServiceError::new("invalid", "it names no source"))?;
                let event = word("event").unwrap_or_else(|| schedule::WEBHOOK_EVENT.to_owned());
                let payload = match &dropped["payload"] {
                    Value::Null => json!({}),
                    payload => payload.clone(),
                };
                self.take_event(&source, &event, word("ext_id"), payload).map(drop)
            })();
            let cleared = match taken {
                Ok(()) => std::fs::remove_file(&path),
                Err(e) => {
                    eprintln!("nightherd-botd: {} is no event: {}", path.display(), e.message);
                    std::fs::rename(&path, path.with_extension("rejected"))
                }
            };
            if let Err(e) = cleared {
                eprintln!("nightherd-botd: cannot clear {}: {e}", path.display());
                break;
            }
        }
    }

    /// Makes runs of the events that were gathered and stopped coming. A
    /// routine that has a run under way, or had one a moment ago, goes on
    /// gathering: its next run stands for all that came meanwhile.
    fn events_tick(&self) {
        self.take_drops();
        let now = self.now();
        let following: Vec<Routine> = {
            let store = self.store();
            store.routines.all().filter(|r| r.state == RoutineState::Active && r.trigger.is_some() && !r.over(now)).cloned().collect()
        };
        for routine in following {
            let (Ok(When::External(trigger)), Some(meta)) = (When::parse(&routine.when), &routine.trigger) else {
                continue;
            };
            // Also what was recorded before a restart, or by another process.
            let events = self.with_inbox(|inbox| inbox.list(&meta.source, meta.cursor.as_deref(), usize::MAX));
            let events = events.unwrap_or_else(|e| {
                eprintln!("nightherd-botd: routine {}: cannot read the events of {}: {}", routine.id, meta.source, e.message);
                Vec::new()
            });
            {
                let mut gathered = self.outside.gathered.lock().unwrap();
                for event in events.into_iter().filter(|event| triggers::matches(&trigger, event)) {
                    gathered.push(&routine.id, event, now);
                }
                if !gathered.ready(&routine.id, meta.debounce_s, now) {
                    continue;
                }
            }
            let mut store = self.store();
            // Paused, changed or deleted meanwhile.
            if store.routines.find(&routine.id).is_none_or(|known| known.state != RoutineState::Active || known.when != routine.when) {
                continue;
            }
            let runs = store.routines.runs(&routine.id);
            let last = runs.iter().rfind(|run| run.state != RunState::Skipped).and_then(|run| time::parse(&run.created_at));
            if runs.iter().any(|run| run.state.open()) || last.is_some_and(|last| now < last + routine.cooldown_s * 1000) {
                continue;
            }
            let Some(events) = self.outside.gathered.lock().unwrap().take(&routine.id, meta.debounce_s, now) else {
                continue;
            };
            let newest = events.last().map(|event| event.id.clone());
            let limit = (routine.started_today(now) >= routine.max_per_day).then(|| format!("the limit of {} runs a day is reached", routine.max_per_day));
            let events = events.iter().map(InboxEvent::for_run).collect();
            if let Err(e) = begin_event_run(&mut store.routines, &routine, newest.as_deref(), events, limit.as_deref(), now) {
                eprintln!("nightherd-botd: routine {}: {e}", routine.id);
            }
        }
    }

    /// Ends the routines that had their runs or whose time passed, and those
    /// for a single time that came and went without a run.
    fn end_over(&self) {
        let now = self.now();
        let ended = {
            let mut store = self.store();
            let mut ended = store.routines.complete_over(now).unwrap_or_else(|e| {
                eprintln!("nightherd-botd: cannot end the routines that are over: {e}");
                Vec::new()
            });
            let once: Vec<Routine> = store.routines.all().filter(|r| r.state == RoutineState::Active).cloned().collect();
            for routine in once {
                let (Ok(when), Ok(zone)) = (When::parse(&routine.when), schedule::zone(&routine.time_zone)) else {
                    continue;
                };
                let open = store.routines.runs(&routine.id).iter().any(|run| run.state.open());
                if when.is_once() && !open && when.next(routine.since_ms, &zone).is_none() {
                    match store.routines.change(&routine.id, now, |routine| routine.state = RoutineState::Completed) {
                        Ok(routine) => ended.push(routine),
                        Err(e) => eprintln!("nightherd-botd: routine {}: {e}", routine.id),
                    }
                }
            }
            let shown: Vec<_> = ended.iter().filter_map(|routine| Some((routine.clone(), self.routine_json(&store, routine).ok()?))).collect();
            shown
        };
        for (routine, json) in ended {
            self.outside.gathered.lock().unwrap().forget(&routine.id);
            self.routine_card(&routine, &json, false);
        }
    }

    /// Now, whatever the time and the limits say.
    pub(super) fn routine_run(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let now = self.now();
        let mut store = self.store();
        let routine = store.routines.get(&params.text("id")?)?.clone();
        if routine.state == RoutineState::Proposed {
            return Err(ServiceError::new("conflict", "it waits to be accepted; approve it first"));
        }
        if store.routines.runs(&routine.id).iter().any(|run| run.state.open()) {
            return Err(ServiceError::new("busy", STILL_GOING));
        }
        let run = store.routines.add_run(&routine, Cause::Person, now, None, now)?;
        Ok(json!({ "run": run_json(&run)? }))
    }

    /// Takes back the run under way. A turn that has begun goes on, but its answer no longer counts.
    pub(super) fn routine_stop(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        self.store().routines.get(&id)?;
        Ok(json!({ "stopped": self.stop_runs(&id, "stopped")? }))
    }

    fn stop_runs(&self, id: &str, why: &str) -> Result<usize, ServiceError> {
        let now = self.now();
        let mut jobs = Vec::new();
        let count = {
            let mut store = self.store();
            let open: Vec<_> = store.routines.runs(id).iter().filter(|run| run.state.open()).cloned().collect();
            for run in &open {
                store.routines.change_run(&run.id, now, |run| {
                    run.state = RunState::Skipped;
                    run.error = Some(why.to_owned());
                })?;
                // By its key: a run that was cut off while it started has not noted the id.
                let key = Some(run_key(run));
                let message = store.messages(&run.bot).iter().rfind(|m| m.client_id == key).cloned();
                let job = store.tasks.of(&run.bot).find(|t| t.client_id == key).map(|t| t.id.clone());
                match message.map(|m| (m.state, m.message_id)) {
                    Some((State::Queued, message)) => drop(store.change(&run.bot, &message, Event::Cancelled, now, |m| {
                        m.state = State::Cancelled;
                        m.next_attempt_ms = None;
                        m.last_error = Some(why.to_owned());
                    })?),
                    Some((State::Delivering, message)) => {
                        drop(store.change(&run.bot, &message, Event::Revoked, now, |m| m.revoked = Some(why.to_owned()))?);
                    }
                    _ => {}
                }
                jobs.extend(job);
            }
            open.len()
        };
        for job in jobs {
            self.finish(&job, TaskState::Stopped, None, Some(why.to_owned()), false)?;
            // Without core `tend` ends it later.
            let _ = self.end_terminal(&job);
        }
        Ok(count)
    }

    /// The next times of something that is not a routine yet.
    pub(super) fn routine_preview(&self, params: Params) -> Reply {
        params.only(&["when", "time_zone"])?;
        let zone_name = params.optional::<String>("time_zone")?.unwrap_or_else(schedule::local_zone_name);
        let zone = schedule::zone(&zone_name)?;
        // "in 20m" and "at 09:00" as the time they come to, counted from now.
        let resolved = schedule::resolve_once(&params.text("when")?, self.now(), &zone)?;
        let when = When::parse(&resolved)?;
        let times = std::iter::successors(when.next(self.now(), &zone), |at| when.next(*at, &zone));
        let times: Vec<u64> = times.take(3).collect();
        let next: Vec<_> = times.iter().map(|at| time::rfc3339(*at)).collect();
        // By the clock the routine goes by, which need not be the reader's.
        let local: Vec<_> = times.iter().map(|at| schedule::local_day_time(*at, &zone)).collect();
        Ok(json!({
            "next": next, "local": local, "event": when.is_event(), "once": when.is_once(), "external": matches!(when, When::External(_)),
            "when": resolved, "time_zone": zone_name,
        }))
    }

    /// What the person's screen should say, each thing once however many windows ask.
    pub(super) fn routine_notices(&self, params: Params) -> Reply {
        params.only(&[])?;
        self.window_until_ms.store(self.now() + WINDOW_MS, Ordering::Relaxed);
        let mut notices = Vec::new();
        // The system is showing them just now; the window asks again soon.
        if self.tending.taken(NOTIFYING) {
            return Ok(json!({ "notices": notices }));
        }
        let mut store = self.store();
        for (id, notice) in self.notices(&mut store)? {
            self.told(&mut store, &id)?;
            notices.push(notice);
        }
        Ok(json!({ "notices": notices }))
    }

    /// The same through the system, while no window asks.
    pub fn notify(&self) -> Result<(), ServiceError> {
        let Some(notify) = &self.options.notify else { return Ok(()) };
        if self.now() < self.window_until_ms.load(Ordering::Relaxed) {
            return Ok(());
        }
        let notices = self.notices(&mut self.store())?;
        for (id, notice) in notices {
            let word = |key: &str| notice[key].as_str().unwrap_or_default().to_owned();
            let (title, text) = match notice["kind"].as_str() {
                Some("proposed") => (format!("@{} suggests a routine", word("bot")), format!("{} ({})", word("name"), word("text"))),
                Some("failed") => (format!("{} failed (@{})", word("name"), word("bot")), word("text")),
                Some("paused") => (format!("{} is paused after it failed again (@{})", word("name"), word("bot")), word("text")),
                Some("outgoing") if notice["state"] == "waiting" => (format!("A message to {} waits for you", word("name")), word("text")),
                Some("outgoing") => (format!("A message to {} was not sent", word("name")), word("text")),
                Some("asks") => (format!("{} needs you (@{})", word("name"), word("bot")), word("text")),
                Some("mention") if notice["room"].is_string() => (format!("{} mentions you in {}", word("name"), word("room_name")), word("text")),
                Some("mention") => (format!("{} mentions you (@{})", word("name"), word("bot")), word("text")),
                Some("draft") => (format!("@{} has a draft for you to send", word("bot")), word("text")),
                _ => (format!("{} (@{})", word("name"), word("bot")), word("text")),
            };
            // First: the person may settle it while it is shown, and what comes of that is news again.
            let outgoing = notice["kind"] == "outgoing";
            if outgoing {
                self.told(&mut self.store(), &id)?;
            }
            // Kept for the next window if this machine cannot show it.
            if notify(&title, &clip(text.trim(), 240)).is_err() {
                if outgoing {
                    self.store().channels.change(&id, self.now(), |out| out.told = false)?;
                }
                self.window_until_ms.store(self.now() + NOTIFY_AGAIN_MS, Ordering::Relaxed);
                break;
            }
            if !outgoing {
                self.told(&mut self.store(), &id)?;
            }
        }
        Ok(())
    }

    /// Not told yet, oldest first, each with the id of its routine, run, message to a channel or question.
    fn notices(&self, store: &mut Store) -> Result<Vec<(String, Value)>, ServiceError> {
        let now = self.now();
        let mut notices = Vec::new();
        for routine in store.routines.all().filter(|r| r.state == RoutineState::Proposed && !r.told) {
            let notice = json!({
                "kind": "proposed", "bot": routine.bot, "routine": routine.id, "name": routine.name, "text": routine.when,
            });
            notices.push((routine.id.clone(), notice));
        }
        let mut runs: Vec<_> = store.routines.all_runs().filter(|run| run.tell).cloned().collect();
        runs.sort_by(|a, b| a.id.cmp(&b.id));
        for run in runs {
            let recent = time::parse(&run.updated_at).is_some_and(|at| now.saturating_sub(at) <= NOTICE_MS);
            let Some(routine) = store.routines.find(&run.routine).filter(|_| recent) else {
                self.told(store, &run.id)?;
                continue;
            };
            let failed = run.state == RunState::Failed;
            let text = if failed { &run.error } else { &run.answer };
            // The failure that paused its routine says so.
            let last = store.routines.runs(&routine.id).last().is_some_and(|last| last.id == run.id);
            let paused = failed && last && routine.state == RoutineState::Paused && routine.consecutive_failures >= MAX_CONSECUTIVE_FAILURES;
            let notice = json!({
                "kind": if paused { "paused" } else if failed { "failed" } else { "done" },
                "bot": run.bot, "routine": run.routine, "name": routine.name, "text": text.as_deref().map(plain),
            });
            notices.push((run.id, notice));
        }
        for out in store.channels.outgoing().filter(|o| for_the_person(o) && !o.told) {
            let notice = json!({
                "kind": "outgoing", "bot": out.bot, "name": out.link, "text": plain(&out.text), "state": out.state,
            });
            notices.push((out.id.clone(), notice));
        }
        for draft in store.drafts.all().filter(|draft| draft.state.waits() && !draft.told) {
            let notice = json!({
                "kind": "draft", "bot": draft.bot, "name": draft.title, "text": plain(&draft.body), "state": draft.state,
                "draft_kind": draft.kind, "target": draft.target,
            });
            notices.push((draft.id.clone(), notice));
        }
        notices.extend(self.asked(store));
        notices.extend(self.mention_notices(store));
        notices.extend(self.approval_notices());
        notices.extend(self.questions(store));
        Ok(notices)
    }

    fn told(&self, store: &mut Store, id: &str) -> Result<(), ServiceError> {
        if let Some(key) = id.strip_prefix(QUESTION) {
            self.question_told(key);
        } else if let Some(id) = id.strip_prefix(APPROVAL) {
            self.approval_told(id);
        } else if let Some(id) = id.strip_prefix(CHOICE) {
            store.told_open(id);
        } else if let Some(id) = id.strip_prefix(super::collab::MENTION) {
            self.mention_told(id);
        } else if store.routines.find(id).is_some() {
            store.routines.change(id, self.now(), |r| r.told = true)?;
        } else if store.channels.out(id).is_ok() {
            store.channels.change(id, self.now(), |out| out.told = true)?;
        } else if store.drafts.get(id).is_ok() {
            store.drafts.change(id, self.now(), |draft| draft.told = true)?;
        } else {
            store.routines.change_run(id, self.now(), |run| run.tell = false)?;
        }
        Ok(())
    }

    fn routine_json(&self, store: &Store, routine: &Routine) -> Reply {
        let mut json = to_json(routine)?;
        for key in ["since_ms", "told", "client_id", "day", "day_runs"] {
            json.as_object_mut().map(|json| json.remove(key));
        }
        let runs = store.routines.runs(&routine.id);
        json["last_run"] = runs.last().map(run_json).transpose()?.unwrap_or_default();
        json["runs_today"] = json!(routine.started_today(self.now()));
        // Whether it ends by itself, and how much of it is left.
        json["lifetime"] = json!(if routine.bounded() { "bounded" } else { "perpetual" });
        if let Some(left) = routine.runs_left() {
            json["runs_left"] = json!(left);
        }
        if let Some(at) = routine.expires_ms() {
            json["expires_at_utc"] = json!(time::rfc3339(at));
        }
        if routine.state == RoutineState::Active && routine.trigger.is_some() {
            json["events_waiting"] = json!(self.outside.gathered.lock().unwrap().waiting(&routine.id));
        }
        if routine.state == RoutineState::Active {
            let next = When::parse(&routine.when)?.next(routine.since_ms, &schedule::zone(&routine.time_zone)?);
            json["next_at"] = json!(next.map(time::rfc3339));
        }
        let found = [&routine.name, &routine.prompt, routine.check.as_deref().unwrap_or_default()].map(guard::scan).concat();
        if !found.is_empty() {
            json["warning"] = json!(guard::describe(&found));
        }
        Ok(json)
    }

    // Starting

    /// Makes runs of the times that came, and returns the runs that want a step.
    pub fn routine_tick(&self) -> Vec<String> {
        // First: one that is over begins nothing more.
        self.end_over();
        self.events_tick();
        let now = self.now();
        let mut store = self.store();
        let active: Vec<_> = store.routines.all().filter(|r| r.state == RoutineState::Active).cloned().collect();
        for routine in active {
            // Both were checked before they were kept.
            let (Ok(when), Ok(zone)) = (When::parse(&routine.when), schedule::zone(&routine.time_zone)) else {
                continue;
            };
            let due = when.due(routine.since_ms, now, routine.grace_s * 1000, &zone);
            let (since, begun) = match due {
                Due::NotYet => continue,
                Due::At(at) => (at, begin(&mut store, &routine, Cause::Schedule, at, None, now)),
                Due::Missed(at) => {
                    let why = "missed: neither the daemon nor this machine was running";
                    // An interval keeps its rhythm.
                    let since = if matches!(when, When::Every(_)) { at } else { now };
                    (since, store.routines.skip(&routine, Cause::Schedule, at, why, now).map_err(ServiceError::from))
                }
            };
            let done = begun.and_then(|()| Ok(store.routines.change(&routine.id, now, |r| r.since_ms = since)?));
            if let Err(e) = done {
                eprintln!("nightherd-botd: routine {}: {}", routine.id, e.message);
            }
        }
        store.routines.all_runs().filter(|run| run.state.open()).map(|run| run.id.clone()).collect()
    }

    /// Something happened to a terminal: starts the routines that wait for it.
    pub fn on_event(&self, event: CoreEvent) {
        let mut terminals = self.terminals.lock().unwrap();
        let known = |seen: Seen| (seen.address, Known { status: Some(seen.status), labels: seen.labels });
        let unknown = || Known { status: None, labels: BTreeMap::new() };
        type Fits = Box<dyn Fn(&Trigger) -> bool>;
        let (address, terminal, fits, mut happened): (String, Known, Fits, Value) = match event {
            CoreEvent::Snapshot(all) => {
                *terminals = all.into_iter().map(known).collect();
                return;
            }
            CoreEvent::Started(seen) => {
                let (address, terminal) = known(seen);
                terminals.insert(address, terminal);
                return;
            }
            CoreEvent::Removed { address } => {
                terminals.remove(&address);
                return;
            }
            CoreEvent::Status { address, status } => {
                let terminal = terminals.entry(address.clone()).or_insert_with(unknown);
                let before = terminal.status.replace(status);
                // For whoever follows the chat of the bot whose terminal it is.
                if let Some(bot) = terminal.labels.get(BOT_LABEL).filter(|_| !address.contains('/') && before != Some(status)) {
                    self.status_changed(bot, json!({ "status": status, "source": "reported" }));
                }
                (address, terminal.clone(), Box::new(move |t| t.status(before, status)), json!({ "status": status }))
            }
            CoreEvent::Labels { address, labels } => {
                let terminal = terminals.entry(address.clone()).or_insert_with(unknown);
                let before = std::mem::replace(&mut terminal.labels, labels.clone());
                let changed: BTreeMap<_, _> = labels.into_iter().filter(|(key, value)| before.get(key) != Some(value)).collect();
                let shown = json!({ "changed": shown(&changed) });
                let fits = move |t: &Trigger| match &t.on {
                    On::Label(key, value) => changed.get(key).is_some_and(|now| value.as_ref().is_none_or(|v| v == now)),
                    _ => false,
                };
                (address, terminal.clone(), Box::new(fits), shown)
            }
            CoreEvent::Exited { address, reason, exit_code } => {
                let terminal = terminals.remove(&address).unwrap_or_else(unknown);
                let happened = json!({ "reason": reason, "exit_code": exit_code });
                (address, terminal, Box::new(|t: &Trigger| t.on == On::Exited), happened)
            }
        };
        drop(terminals);
        // On another machine, or the daemon's own.
        if address.contains('/') || terminal.labels.contains_key(DAEMON_LABEL) {
            return;
        }
        happened["terminal"] = json!(address);
        happened["labels"] = shown(&terminal.labels);
        let now = self.now();
        let mut store = self.store();
        // Whose doing it was: what a bot or its subagents do never starts the bot's own routines.
        let task = terminal.labels.get(TASK_LABEL).and_then(|id| store.tasks.find(id));
        // A routine's session of its own is the bot; another subagent only works for it.
        let itself = terminal.labels.get(BOT_LABEL).or(task.filter(|t| t.run.is_some()).map(|t| &t.bot)).cloned();
        let doer = itself.clone().or(task.map(|t| t.bot.clone()));
        if let Some(doer) = &doer {
            happened["bot"] = json!(doer);
        }
        let waiting: Vec<_> = store.routines.all().filter(|r| r.state == RoutineState::Active && doer.as_ref() != Some(&r.bot)).cloned().collect();
        for routine in waiting {
            let Ok(When::Event(trigger)) = When::parse(&routine.when) else {
                continue;
            };
            let of_it = trigger.label.as_ref().is_none_or(|(key, value)| {
                terminal.labels.get(key) == Some(value) || key == BOT_LABEL && itself.as_ref() == Some(value)
            });
            if of_it && fits(&trigger) {
                let mut happened = happened.clone();
                happened["event"] = json!(match trigger.on {
                    On::Done => "done",
                    On::Blocked => "blocked",
                    On::Error => "error",
                    On::Exited => "exited",
                    On::Label(..) => "label",
                });
                if let Err(e) = begin(&mut store, &routine, Cause::Event, now, Some(happened), now) {
                    eprintln!("nightherd-botd: routine {}: {}", routine.id, e.message);
                }
            }
        }
    }

    /// Follows core's events while there are bots: some routine may wait for one,
    /// and a bot for the person.
    fn watch(self: &Arc<Self>, stop: &Arc<AtomicBool>) {
        let wanted = |service: &Service| registry::list(&service.home).is_ok_and(|(bots, _)| !bots.is_empty());
        {
            let mut watching = self.watching.lock().unwrap();
            if watching.under_way || self.now() < watching.again_ms || !wanted(self) {
                return;
            }
            watching.under_way = true;
        }
        let (service, stop) = (Arc::clone(self), Arc::clone(stop));
        thread::spawn(move || {
            let _ = service.core.watch(&mut |event| {
                if let Some(event) = event {
                    service.on_event(event);
                }
                !stop.load(Ordering::Relaxed) && wanted(&service)
            });
            // What it knew gets old from now on.
            service.terminals.lock().unwrap().clear();
            *service.watching.lock().unwrap() = Watching { under_way: false, again_ms: service.now() + WATCH_AGAIN_MS };
        });
    }

    /// The daemon's look at everything about routines. A check can take a while, so each run has its own thread.
    pub(super) fn routines_all(self: &Arc<Self>, stop: &Arc<AtomicBool>) {
        self.watch(stop);
        let untold = {
            let store = self.store();
            let routines = &store.routines;
            routines.all().any(|r| r.state == RoutineState::Proposed && !r.told)
                || routines.all_runs().any(|run| run.tell)
                || store.channels.outgoing().any(|o| for_the_person(o) && !o.told)
                || !self.questions(&store).is_empty()
                || !self.approval_notices().is_empty()
        };
        if untold && !self.tending.taken(NOTIFYING) {
            let service = Arc::clone(self);
            thread::spawn(move || {
                let Some(_notifying) = Flushing::begin(&service.tending, NOTIFYING) else { return };
                if let Err(e) = service.notify() {
                    eprintln!("nightherd-botd: cannot notify: {}", e.message);
                }
            });
        }
        for id in self.routine_tick() {
            if self.tending.taken(&id) {
                continue;
            }
            let service = Arc::clone(self);
            thread::spawn(move || match service.step_run(&id) {
                // Core comes back, a deleted bot's runs go, and a bot's subagents end.
                Err(e) if !["core_unavailable", "not_found", "busy"].contains(&e.code) => {
                    eprintln!("nightherd-botd: routine run {id}: {}", e.message);
                }
                _ => {}
            });
        }
    }

    // Running

    /// Takes a run one step further, and returns where it stands.
    pub fn step_run(&self, id: &str) -> Result<RunState, ServiceError> {
        let state = || Ok(self.store().routines.run(id)?.state);
        let Some(_stepping) = Flushing::begin(&self.tending, id) else {
            return state();
        };
        let (run, routine) = {
            let store = self.store();
            let run = store.routines.run(id)?.clone();
            let routine = store.routines.get(&run.routine)?.clone();
            (run, routine)
        };
        match run.state {
            RunState::Due if run.next_attempt_ms.is_some_and(|at| at > self.now()) => {}
            RunState::Due => self.start_run(&routine, &run)?,
            RunState::Queued | RunState::Running if run.task.is_some() => self.follow_job(&routine, &run)?,
            RunState::Queued | RunState::Running => self.follow_turn(&routine, &run)?,
            RunState::Done | RunState::Failed | RunState::Skipped => {}
        }
        state()
    }

    fn start_run(&self, routine: &Routine, run: &Run) -> Result<(), ServiceError> {
        let config = registry::load(&self.home, &routine.bot)?;
        let mut run = run.clone();
        if let Some(script) = &routine.check {
            match self.check(routine, &run, &config, script) {
                Check::Go(output) => run.check = Some(output).filter(|o| !o.is_empty()),
                Check::Nothing => {
                    let mut store = self.store();
                    if store.routines.run(&run.id)?.state.open() {
                        store.routines.skip_run(&run.id, "the check found nothing to do", self.now())?;
                    }
                    return Ok(());
                }
                Check::Failed(error) => return self.run_failed(routine, &run, &format!("the check failed: {error}")),
            }
        }
        let now = self.now();
        let mut store = self.store();
        // Stopped or deleted while the check ran.
        if store.routines.run(&run.id)?.state != RunState::Due {
            return Ok(());
        }
        // The last with something in it: a quiet one that found nothing has no answer.
        let last = store.routines.runs(&routine.id).iter().rfind(|r| r.state == RunState::Done && r.answer.is_some()).cloned();
        // As it is now: what the last run said is kept with it.
        let routine = &store.routines.get(&routine.id)?.clone();
        let text = prompt(routine, &run, last.as_ref(), now);
        // The same key after a crash in between: it is not started twice.
        let key = run_key(&run);
        let (message_id, task) = if routine.fresh {
            // The bot may have been changed since the routine was made.
            let driver = match self.fresh_driver(&config) {
                // In a terminal its own program decides, so it has to be one that asks.
                Ok(driver) if !driver.structured() => self.may_reach(&config).map(|()| driver).map_err(ServiceError::from),
                found => found,
            };
            let driver = match driver {
                Ok(driver) => driver,
                Err(e) => {
                    drop(store);
                    return self.run_failed(routine, &run, &e.message);
                }
            };
            let task = job(routine, &config, &run, text, key, self.home.bot(&routine.bot)?.dir, driver)?;
            match store.tasks.add(task, now) {
                Ok((task, _)) => (None, Some(task.id)),
                // The bot has too many subagents. It is no failure to wait for one to end.
                Err(e) if e.kind() == std::io::ErrorKind::ResourceBusy => {
                    store.routines.change_run(&run.id, now, |run| {
                        run.next_attempt_ms = Some(now + BUSY_MS);
                        run.error = Some(e.to_string());
                    })?;
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            let new = NewMessage {
                bot: routine.bot.clone(),
                kind: Kind::Routine,
                from: routine.id.clone(),
                text,
                message_id: None,
                client_id: Some(key),
                trail: None,
                origin: None,
                hand_off: false,
            };
            (Some(store.enqueue(new, now)?.0.message_id), None)
        };
        // The run, and what it began: a stop of the bot ends both.
        let of_run = crate::work::run(&run.id);
        store.work.add(&of_run, crate::work::Kind::Run, &routine.bot, None, now)?;
        if let Some(message) = &message_id {
            store.work.add(&crate::work::turn(&routine.bot, message), crate::work::Kind::Turn, &routine.bot, Some(of_run.clone()), now)?;
        }
        if let Some(task) = &task {
            store.work.add(&crate::work::task(task), crate::work::Kind::Task, &routine.bot, Some(of_run), now)?;
        }
        // First: cut off in between, it counts twice and not never.
        if !run.counted {
            store.routines.count(&routine.id, now)?;
        }
        store.routines.change_run(&run.id, now, |known| {
            known.state = RunState::Queued;
            known.next_attempt_ms = None;
            known.error = None;
            known.check = run.check;
            known.counted = true;
            known.message_id = message_id;
            known.task = task;
        })?;
        Ok(())
    }

    /// Asks the routine's script whether there is something to do: 0 yes, 1 no,
    /// anything else is a failure. It runs where the bot works.
    fn check(&self, routine: &Routine, run: &Run, config: &BotConfig, script: &str) -> Check {
        let mut command = shell(script);
        let last = self.store().routines.runs(&routine.id).iter().rfind(|r| r.state == RunState::Done).map(|r| r.created_at.clone());
        let dir = config.working_directory.clone().or_else(|| self.home.bot(&config.id).ok().map(|paths| paths.dir));
        command
            .current_dir(dir.unwrap_or_default())
            .env_remove("HC_TERMINAL_ID")
            .env("HERDR_ROUTINE", &routine.id)
            .env("HERDR_BOT", &routine.bot)
            .env("HERDR_LAST_RUN", last.unwrap_or_default())
            .env("HERDR_EVENT", run.event.as_ref().map(Value::to_string).unwrap_or_default());
        match process::run(&mut command, CHECK_TIMEOUT) {
            Ok(out) => match out.code {
                Some(0) => Check::Go(clip(out.stdout.trim(), MAX_CHECK_OUTPUT)),
                Some(1) => Check::Nothing,
                code => {
                    let code = code.map_or("ended by a signal".into(), |code| format!("exit code {code}"));
                    let said = clip(out.stderr.trim(), 300);
                    Check::Failed(if said.is_empty() { code } else { format!("{code}: {said}") })
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Check::Failed("it took longer than a minute".into()),
            Err(e) => Check::Failed(e.to_string()),
        }
    }

    /// In the bot's own session: from its queue to the end of the turn.
    fn follow_turn(&self, routine: &Routine, run: &Run) -> Result<(), ServiceError> {
        let (message, answer) = {
            let store = self.store();
            let id = run.message_id.as_deref().unwrap_or_default();
            (store.get(&run.bot, id).cloned(), store.answer(&run.bot, id).cloned())
        };
        let Some(message) = message else {
            return self.run_failed(routine, run, "its message is gone");
        };
        match message.state {
            State::Queued | State::Delivering => return Ok(()),
            State::Failed => {
                let error = message.last_error.unwrap_or_else(|| "it could not be delivered".into());
                return self.run_failed(routine, run, &error);
            }
            State::Cancelled => {
                return self.change_open(run, |run| {
                    run.state = RunState::Skipped;
                    run.error = Some("its message was taken back".into());
                });
            }
            State::Delivered => {}
        }
        if let Some(answer) = answer {
            // What was taken from its screen is not sure to be its answer.
            return if answer.failed { self.run_failed(routine, run, &clip(&answer.text, 300)) } else { self.run_done(routine, run, Some(answer.text), !answer.sure || answer.screen) };
        }
        if run.state == RunState::Queued {
            self.change_open(run, |run| run.state = RunState::Running)?;
        }
        // Its harness reports the answer. If it does not, the turn is over once the bot is idle for a while.
        let config = registry::load(&self.home, &run.bot)?;
        if config.driver.is_some_and(Driver::structured) {
            // Without a terminal its session says what it is at.
            return match self.session_status(&run.bot) {
                Some(SessionStatus::Working | SessionStatus::Waiting) => {
                    self.since.lock().unwrap().remove(&run.id);
                    Ok(())
                }
                // A turn without words leaves no answer.
                Some(_) if self.lasted(&run.id, "idle", SILENT_MS) => {
                    self.run_done(routine, run, None, false)
                }
                None if self.lasted(&run.id, "gone", GONE_MS) => {
                    self.run_failed(routine, run, "the bot's program ended")
                }
                _ => Ok(()),
            };
        }
        // A program started since knows nothing of it, and after a reboot core has only the terminal left.
        let same = |t: &Terminal| message.terminal.as_ref().is_none_or(|had| *had == t.address);
        let terminal = match self.core.find(BOT_LABEL, &run.bot)?.filter(same) {
            Some(terminal) if self.lost_program(&config, &terminal)? => None,
            found => found,
        };
        let Some(terminal) = terminal else {
            // Its answer may still be on its way.
            return if self.lasted(&run.id, "gone", GONE_MS) { self.run_failed(routine, run, "the bot's program ended") } else { Ok(()) };
        };
        if !terminal.status.ready() {
            self.since.lock().unwrap().remove(&run.id);
            return Ok(());
        }
        let limit = if config.command.is_none() && is_known_harness(&config.harness) { SILENT_MS } else { IDLE_MS };
        if self.lasted(&run.id, "idle", limit) { self.run_done(routine, run, None, false) } else { Ok(()) }
    }

    /// In a session of its own, as a subagent (see `subagents`).
    fn follow_job(&self, routine: &Routine, run: &Run) -> Result<(), ServiceError> {
        let task = self.store().tasks.find(run.task.as_deref().unwrap_or_default()).cloned();
        let Some(task) = task else {
            return self.run_failed(routine, run, "its subagent is gone");
        };
        match task.state {
            TaskState::Starting | TaskState::Blocked => Ok(()),
            TaskState::Running if run.state == RunState::Running => Ok(()),
            TaskState::Running => self.change_open(run, |run| run.state = RunState::Running),
            TaskState::Done => self.run_done(routine, run, task.report, false),
            TaskState::Failed => self.run_failed(routine, run, task.error.as_deref().unwrap_or("its subagent failed")),
            TaskState::Stopped => self.change_open(run, |run| {
                run.state = RunState::Skipped;
                run.error = Some("the person stopped it".into());
            }),
        }
    }

    fn run_done(&self, routine: &Routine, run: &Run, answer: Option<String>, unsure: bool) -> Result<(), ServiceError> {
        let answer = answer.filter(|a| !a.trim().is_empty());
        let nothing_new = routine.quiet && {
            let store = self.store();
            let last = store.routines.runs(&routine.id).iter().rfind(|r| r.state == RunState::Done && r.answer.is_some());
            let last = last.and_then(|r| r.answer.as_deref());
            answer.as_ref().is_none_or(|a| says_nothing(a) || last == Some(&*clip(a.trim(), MAX_ANSWER)))
        };
        // What there is to tell. A quiet run that found nothing tells nobody anything.
        let report = answer.as_ref().filter(|a| !nothing_new && !says_nothing(a));
        let delivered_to = match report {
            Some(text) => match self.deliver(routine, run, text, unsure)? {
                Some(to) => Some(to),
                // Stopped, or gone with its bot, whose transcript must not begin again.
                None => return Ok(()),
            },
            None => None,
        };
        let ended = self.end_open(run, |run| {
            run.state = RunState::Done;
            run.answer = answer.as_ref().filter(|a| !says_nothing(a)).map(|a| clip(a.trim(), MAX_ANSWER));
            run.nothing_new = nothing_new;
            run.unsure = unsure;
            run.error = None;
            run.delivered_to = delivered_to;
            run.tell = routine.notify && !nothing_new;
        })?;
        if ended {
            self.run_counted(routine, Outcome { failed: false, report: report.map(String::as_str) }, None)?;
        }
        Ok(())
    }

    /// Puts what a run has to say where the routine's reports go: the chat
    /// with its bot, the conversation it was asked for in, a room, or a
    /// linked channel of a messenger. A room that is gone, or that the bot
    /// is no longer in, leaves it in the chat with a note; so does a channel
    /// whose link is gone or off. To a channel it goes by itself only where
    /// the person said that routines report (`notices`): anywhere else it
    /// waits for their word, and is in the chat meanwhile. Returns where it
    /// went; nothing for a run that is over.
    fn deliver(&self, routine: &Routine, run: &Run, text: &str, unsure: bool) -> Result<Option<String>, ServiceError> {
        let wanted = match routine.deliver_to.as_deref() {
            Some(DELIVER_ORIGIN) => routine.origin.as_ref().and_then(|origin| origin.conv.strip_prefix(room_conv("").as_str())).map(str::to_owned),
            Some(to) => to.strip_prefix(DELIVER_ROOM).map(str::to_owned),
            None => None,
        };
        let now = self.now();
        let mut store = self.store();
        if !store.routines.run(&run.id).is_ok_and(|run| run.state.open()) {
            return Ok(None);
        }
        let mut note = None;
        if let Some(room) = wanted {
            // No further bot is reached from a report: nobody asked them.
            let hop = store.rooms.get(&room).map(|room| room.max_hops);
            let posted = hop.map_err(ServiceError::from).and_then(|hop| {
                let new = NewRoomMessage {
                    message_id: new_message_id(now),
                    client_id: Some(format!("run-{}", run.id)),
                    from: routine.bot.clone(),
                    text: text.to_owned(),
                    hop,
                    turn_id: None,
                    via: None,
                    attachments: Vec::new(),
                };
                self.post(&mut store, &room, new)
            });
            match posted {
                Ok(_) => return Ok(Some(format!("{DELIVER_ROOM}{room}"))),
                Err(e) => note = Some(format!("_The room {room} could not take this report ({}), so it is here._", e.message)),
            }
        }
        let mut went = DELIVER_DM.to_owned();
        if let Some(link) = routine.deliver_channel() {
            match self.report_to_channel(&mut store, routine, run, link, text, unsure)? {
                Reported::Queued => went = format!("{DELIVER_CHANNEL}{link}"),
                // It is in the chat as what waits for their word, with what it says.
                Reported::Waits => {}
                Reported::Not(why) => note = Some(format!("_This report could not go to its channel ({why}), so it is here._")),
            }
        }
        // A bot in its own session has answered in its transcript already.
        if run.task.is_some() || note.is_some() {
            let text = match &note {
                Some(note) => format!("{text}\n\n{note}"),
                None => text.to_owned(),
            };
            let found = NewReply { id: Some(format!("run-{}", run.id)), text, by_routine: true, ..NewReply::default() };
            store.reply(&run.bot, found, now)?;
        }
        Ok(Some(went))
    }

    /// A run of a routine ended: counts it, ends a routine that had its
    /// runs, and pauses one that failed too often in a row. The person is
    /// told of that once, in the chat with its bot, with why it failed.
    fn run_counted(&self, routine: &Routine, outcome: Outcome, error: Option<&str>) -> Result<(), ServiceError> {
        let now = self.now();
        let (after, json) = {
            let mut store = self.store();
            // Deleted while it ran.
            let Some(before) = store.routines.find(&routine.id).map(|known| known.state) else {
                return Ok(());
            };
            let after = store.routines.record_outcome(&routine.id, outcome, now)?;
            if after.state == before {
                return Ok(());
            }
            if after.state == RoutineState::Paused {
                let why = error.unwrap_or("its run failed");
                let text = format!(
                    "The routine \"{}\" failed {MAX_CONSECUTIVE_FAILURES} times in a row and is paused now. The last time: {}\n\nResume \
                     it once that is fixed.",
                    after.name,
                    clip(why, 500)
                );
                store.notice(&after.bot, &new_message_id(now), &text, now)?;
            }
            let json = self.routine_json(&store, &after)?;
            (after, json)
        };
        if after.state == RoutineState::Paused {
            self.outside.gathered.lock().unwrap().forget(&after.id);
            self.audited(audit::DAEMON, Some(&after.bot), "routine", format!("{} ({}): failed {MAX_CONSECUTIVE_FAILURES} times in a row", after.name, after.id), "paused");
        }
        self.routine_card(&after, &json, false);
        Ok(())
    }

    /// Another attempt later, or the end.
    fn run_failed(&self, routine: &Routine, run: &Run, error: &str) -> Result<(), ServiceError> {
        let again = run.attempt <= routine.retries;
        let wait = (RETRY_BASE_MS << (run.attempt - 1).min(8)).min(RETRY_MAX_MS);
        let at = self.now() + wait;
        // The run that pauses its routine is told of whatever the routine says of notices: once, with why.
        let pauses = !again && {
            let store = self.store();
            store.routines.find(&routine.id).is_some_and(|known| {
                known.state == RoutineState::Active && known.consecutive_failures + 1 >= MAX_CONSECUTIVE_FAILURES
            })
        };
        let ended = self.end_open(run, |run| {
            run.error = Some(clip(error, 1_000));
            if again {
                run.state = RunState::Due;
                run.attempt += 1;
                run.next_attempt_ms = Some(at);
                run.message_id = None;
                run.task = None;
                run.check = None;
            } else {
                run.state = RunState::Failed;
                run.tell = routine.notify || pauses;
            }
        })?;
        if ended && !again {
            self.run_counted(routine, Outcome { failed: true, report: None }, Some(error))?;
        }
        Ok(())
    }

    /// Changes a run, unless it was stopped meanwhile.
    fn change_open(&self, run: &Run, change: impl FnOnce(&mut Run)) -> Result<(), ServiceError> {
        self.end_open(run, change).map(drop)
    }

    /// The same, and whether it was still open to be changed.
    fn end_open(&self, run: &Run, change: impl FnOnce(&mut Run)) -> Result<bool, ServiceError> {
        let mut store = self.store();
        let open = store.routines.run(&run.id)?.state.open();
        if open {
            store.routines.change_run(&run.id, self.now(), change)?;
        }
        Ok(open)
    }

    /// Takes what a person or a bot said about a routine. A single time is
    /// written out as the time it comes to.
    fn apply(&self, routine: &mut Routine, params: &Params) -> Result<(), ServiceError> {
        fn set<T: serde::de::DeserializeOwned>(params: &Params, key: &str, place: &mut T) -> Result<(), ServiceError> {
            if let Some(value) = params.optional(key)? {
                *place = value;
            }
            Ok(())
        }
        set(params, "name", &mut routine.name)?;
        set(params, "prompt", &mut routine.prompt)?;
        set(params, "when", &mut routine.when)?;
        set(params, "time_zone", &mut routine.time_zone)?;
        set(params, "grace_s", &mut routine.grace_s)?;
        set(params, "retries", &mut routine.retries)?;
        set(params, "fresh", &mut routine.fresh)?;
        set(params, "quiet", &mut routine.quiet)?;
        set(params, "notify", &mut routine.notify)?;
        set(params, "cooldown_s", &mut routine.cooldown_s)?;
        set(params, "max_per_day", &mut routine.max_per_day)?;
        if params.has("check") {
            routine.check = params.optional("check")?;
        }
        // Each of these is taken away by saying it empty.
        if params.has("expires_at") {
            routine.expires_at = params.optional::<String>("expires_at")?.filter(|at| !at.trim().is_empty());
        }
        if params.has("max_runs") {
            routine.max_runs = params.optional::<u32>("max_runs")?.filter(|runs| *runs > 0);
        }
        if params.has("deliver_to") {
            routine.deliver_to = params.optional::<String>("deliver_to")?.filter(|to| !to.trim().is_empty());
        }
        let zone = schedule::zone(&routine.time_zone)?;
        if params.has("when") {
            routine.when = schedule::resolve_once(&routine.when, self.now(), &zone)?;
        }
        let when = When::parse(&routine.when)?;
        // A single time has one run, unless more were asked for; what is
        // no longer a single time has no such bound left over.
        if params.has("when") && !params.has("max_runs") && !when.is_once() && routine.max_runs == Some(1) && routine.total_runs == 0 {
            routine.max_runs = None;
        }
        match (&when, params.optional::<u64>("debounce_s")?) {
            (When::External(trigger), debounce) => {
                let known = routine.trigger.take().filter(|known| known.source == trigger.source);
                let mut meta = TriggerMeta::of(trigger);
                if let Some(known) = known {
                    (meta.cursor, meta.debounce_s) = (known.cursor, known.debounce_s);
                }
                meta.debounce_s = debounce.unwrap_or(meta.debounce_s);
                routine.trigger = Some(meta);
            }
            (_, Some(_)) => {
                return Err(ServiceError::new("invalid", "only events from outside are gathered; a debounce is for a routine that follows them"));
            }
            _ => {}
        }
        Ok(())
    }

    /// The room that reports are to go to is there. Asked before the store is held.
    fn room_is_there(&self, params: &Params) -> Result<(), ServiceError> {
        let to = params.optional::<String>("deliver_to")?;
        match to.as_deref().and_then(|to| to.trim().strip_prefix(DELIVER_ROOM)) {
            Some(room) if self.store().rooms.get(room).is_err() => {
                Err(ServiceError::new("not_found", format!("there is no room {room:?} for its reports to go to")))
            }
            _ => Ok(()),
        }
    }

    /// How a run beside the bot's own session is started: behind the
    /// adapter of its harness where there is one, with the daemon's safety
    /// review looking at what it does, and in a terminal otherwise. There
    /// its own program decides, so one that skips approvals is refused.
    fn fresh_driver(&self, config: &BotConfig) -> Result<Driver, ServiceError> {
        let known = self.harnesses()?;
        // A bot that runs without a terminal itself can do so beside itself.
        let own = config.driver.filter(|driver| driver.structured());
        let driver = match own.map(|own| self.job_driver(config, Some(own), &known)) {
            Some(Ok(driver)) => driver,
            _ => self.job_driver(config, None, &known)?,
        };
        if !driver.structured() && tasks::approves_itself(&config.argv()?) {
            let error = "this bot runs in a terminal without asking for approval; its routines have to run in its own session, not fresh";
            return Err(ServiceError::new("not_allowed", error));
        }
        Ok(driver)
    }

    /// A fresh run starts an agent that nobody watches, so it has to be one
    /// that something looks at.
    fn runs_alone(&self, routine: &Routine, config: &BotConfig) -> Result<(), ServiceError> {
        match routine.fresh {
            true => self.fresh_driver(config).map(drop),
            false => Ok(()),
        }
    }
}

enum Check {
    Go(String),
    Nothing,
    Failed(String),
}

/// The app whose connection the events of `source` come from, if one does.
fn source_app(source: &str) -> Option<&'static str> {
    SOURCE_APPS.iter().find(|(known, _)| *known == source).map(|(_, app)| *app)
}

/// A routine in a line, for the record: never its prompt or its check.
fn described(routine: &Routine) -> String {
    let mut line = format!("{} ({}): {}", routine.name, routine.id, routine.when);
    if let Some(to) = &routine.deliver_to {
        line.push_str(&format!(", reports to {to}"));
    }
    if let Some(origin) = &routine.origin {
        line.push_str(&format!(", asked for in {}", origin.conv));
    }
    line
}

/// Where the card of a routine is: the conversation it was asked for in,
/// or the chat with its bot.
fn card_place(routine: &Routine) -> (String, String) {
    let conv = routine.origin.as_ref().map_or_else(|| bot_conv(&routine.bot), |origin| origin.conv.clone());
    (conv, format!("routine-{}", routine.id))
}

/// Records a run, or why there is none.
fn begin(store: &mut Store, routine: &Routine, cause: Cause, due: u64, event: Option<Value>, now: u64) -> Result<(), ServiceError> {
    let runs = store.routines.runs(&routine.id);
    let due_at = time::rfc3339(due);
    // A crash came before the time was marked as dealt with.
    if cause == Cause::Schedule && runs.last().is_some_and(|run| run.cause == cause && run.due_at == due_at) {
        return Ok(());
    }
    let started = |run: &&Run| run.state != RunState::Skipped;
    let last = runs.iter().rfind(started).and_then(|run| time::parse(&run.created_at));
    let why = if runs.iter().any(|run| run.state.open()) {
        Some(STILL_GOING.to_owned())
    } else if last.is_some_and(|last| now < last + routine.cooldown_s * 1000) {
        Some("too soon after the last run".to_owned())
    } else if routine.started_today(now) >= routine.max_per_day {
        Some(format!("the limit of {} runs a day is reached", routine.max_per_day))
    } else {
        None
    };
    match why {
        Some(why) => store.routines.skip(routine, cause, due, &why, now)?,
        None => drop(store.routines.add_run(routine, cause, due, event, now)?),
    }
    Ok(())
}

fn shell(script: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd");
        // cmd has rules of its own for quotes: with /S it takes off the outer ones and leaves the rest.
        command.args(["/D", "/S", "/C"]).raw_arg(format!("\"{script}\""));
        command
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new("sh");
        command.args(["-c", script]).process_group(0);
        command
    }
}

/// Labels for the bot to read. Nightherd's own say nothing to it.
fn shown(labels: &BTreeMap<String, String>) -> Value {
    let labels = labels.iter().filter(|(key, _)| !key.starts_with("herdr."));
    labels.map(|(key, value)| (key.clone(), json!(clip(value, 200)))).collect::<Map<_, _>>().into()
}

fn clip(text: &str, max: usize) -> String {
    match text.len() <= max {
        true => text.to_owned(),
        false => format!("{}…", &text[..text.floor_char_boundary(max)]),
    }
}

/// What an attempt starts goes by this key, so that it is started once.
pub(super) fn run_key(run: &Run) -> String {
    format!("routine:{}:{}", run.id, run.attempt)
}

/// Without the marks of Markdown: a notification shows them as they are.
pub(super) fn plain(text: &str) -> String {
    let lines = text.lines().map(|line| line.trim_start_matches('#').replace("**", "").replace('`', ""));
    lines.map(|line| line.trim().to_owned()).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n")
}

/// What the bot reads when a routine is due. What happened, what the check
/// printed and what the last run said are JSON, so they cannot pass for the
/// text around them.
fn prompt(routine: &Routine, run: &Run, last: Option<&Run>, now: u64) -> String {
    let zone = schedule::zone(&routine.time_zone).unwrap_or(jiff::tz::TimeZone::UTC);
    let cause = match run.cause {
        Cause::Schedule => situation::Cause::Due { when: &routine.when },
        Cause::Event => situation::Cause::Event { when: &routine.when },
        Cause::Person => situation::Cause::Person,
    };
    let name = json!(routine.name).to_string();
    let time = schedule::local_time(now, &zone);
    let quiet = routine.quiet.then_some(NOTHING_NEW);
    let previous_time = last.and_then(|run| time::parse(&run.created_at)).map(|at| schedule::local_time(at, &zone));
    let told = |event: Option<&str>, previous: Option<&str>| {
        situation::routine(&situation::Routine {
            name: &name,
            cause: &cause,
            time: &time,
            previous_time: previous_time.as_deref(),
            prompt: routine.prompt.trim(),
            event_json: event,
            previous_json: previous,
            nothing_new: quiet,
        })
    };
    let output = run.check.as_deref();
    // The bot's own session has what it said before; a new one has only this.
    let result = routine.last_report.as_deref().or(last.and_then(|run| run.answer.as_deref())).filter(|_| routine.fresh);
    // Escapes can make a block much longer than what is in it: then the bot gets the start of it.
    let mut most = MAX_TEXT_BYTES;
    while most > 0 {
        let mut facts = Map::new();
        if !run.events.is_empty() {
            // All that came together, each cut to its share.
            let share = (most / run.events.len()).max(200);
            let events = run.events.iter().map(|event| match event.to_string().len() <= share {
                true => event.clone(),
                false => json!({ "id": event["id"], "kind": event["kind"], "received_at": event["received_at"], "cut": clip(&event["payload"].to_string(), share) }),
            });
            facts.insert("events".into(), events.collect());
        } else if let Some(event) = &run.event {
            facts.insert("event".into(), event.clone());
        }
        if let Some(text) = output {
            facts.insert("check_output".into(), json!(clip(text, most)));
        }
        let previous = result.map(|text| situation::block(&json!({ "last_result": clip(text, most.min(2_000)) })));
        if facts.is_empty() && previous.is_none() {
            break;
        }
        let event = (!facts.is_empty()).then(|| situation::block(&Value::Object(facts)));
        let text = told(event.as_deref(), previous.as_deref());
        if text.len() <= MAX_TEXT_BYTES {
            return text;
        }
        most /= 2;
    }
    told(None, None)
}

/// Begins the run for events from outside that came together, or records
/// that the day's limit held it back. The routine's place in its inbox is
/// kept first: if that cannot be written there is no run, and the events
/// are read again later; and once it is written, a stop before the run is
/// recorded does not bring the same events back for a second run.
fn begin_event_run(
    routines: &mut crate::routines::Routines,
    routine: &Routine,
    newest: Option<&str>,
    events: Vec<Value>,
    limit: Option<&str>,
    now: u64,
) -> std::io::Result<()> {
    // Where it stands in the store now, not in `routine`: that was read
    // before the store was held, and its place may have been changed since
    // (turning it on again begins at the newest event).
    let before = routines.get(&routine.id)?.trigger.as_ref().and_then(|trigger| trigger.cursor.clone());
    routines.set_cursor(&routine.id, newest, now)?;
    let begun = match limit {
        Some(why) => routines.skip(routine, Cause::Event, now, why, now),
        None => routines.add_event_run(routine, now, events, now).map(drop),
    };
    if begun.is_err() {
        // Nothing stands for them yet: back to where it was, as far as that
        // can still be written, so that they are gathered again.
        // One that is gone meanwhile has no place to go back to.
        if routines.find(&routine.id).is_some()
            && let Err(e) = routines.set_cursor(&routine.id, before.as_deref(), now)
        {
            eprintln!("nightherd-botd: routine {}: cannot go back in its inbox: {e}", routine.id);
        }
    }
    begun
}

/// The bot itself, in a session of its own for one run: behind the adapter
/// of its harness, where the daemon's safety review looks at what it does,
/// or in a terminal.
fn job(routine: &Routine, config: &BotConfig, run: &Run, text: String, key: String, dir: PathBuf, driver: Driver) -> Result<Task, ServiceError> {
    let structured = driver.structured();
    // Nobody watches it: where the bot's own program would decide by itself, the review does.
    let autonomy = match config.autonomy {
        autonomy if autonomy.loose() => Autonomy::Balanced,
        autonomy => autonomy,
    };
    Ok(Task {
        id: String::new(),
        client_id: Some(key),
        bot: routine.bot.clone(),
        title: routine.name.clone(),
        text,
        harness: config.harness.clone(),
        argv: config.argv()?,
        known_harness: config.command.is_none() && is_known_harness(&config.harness),
        coding: false,
        cloud: None,
        working_directory: config.working_directory.clone().unwrap_or(dir),
        driver: Some(driver),
        command: config.command.clone().filter(|_| structured),
        model: config.model.clone().filter(|_| structured),
        autonomy: structured.then_some(autonomy),
        // The apps of its bot, by their grades (see `service::connectors`).
        plugins: if structured { config.plugins.clone() } else { Vec::new() },
        origin_conv: Some(crate::timeline::bot_conv(&routine.bot)),
        work_tree: Some(crate::work::run(&run.id)),
        progress: None,
        outlive_parent: true,
        keep_open: false,
        chain: 0,
        outside: false,
        state: TaskState::Starting,
        sent: false,
        attempts: 0,
        terminal: None,
        parent_terminal: None,
        report: None,
        error: None,
        run: Some(run.id.clone()),
        from_routine: false,
        tell: false,
        message_id: None,
        cleaned: false,
        created_at: String::new(),
        updated_at: String::new(),
    })
}

fn run_json(run: &Run) -> Reply {
    let mut json = to_json(run)?;
    for key in ["tell", "counted"] {
        json.as_object_mut().map(|json| json.remove(key));
    }
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn going_back_in_the_inbox_keeps_a_place_that_changed_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let mut routines = crate::routines::Routines::open(tmp.path().join("routines")).unwrap();
        let new: Routine = serde_json::from_value(json!({
            "id": "", "bot": "ada", "name": "Deploys", "prompt": "Say what was deployed", "when": "on webhook deploy",
            "time_zone": "UTC", "grace_s": 3600, "retries": 0, "fresh": true, "quiet": true, "notify": true,
            "cooldown_s": 60, "max_per_day": 10, "state": "active", "since_ms": 0, "created_at": "", "updated_at": "",
        }))
        .unwrap();
        let (routine, _) = routines.add(new, 1_000).unwrap();
        let cursor = |routines: &crate::routines::Routines| routines.get(&routine.id).unwrap().trigger.as_ref().unwrap().cursor.clone();

        // What the loop read before it held the store: the place was `e1`.
        let read = routines.set_cursor(&routine.id, Some("e1"), 2_000).unwrap();
        // Meanwhile the person turned it on again, which begins anew.
        routines.set_cursor(&routine.id, None, 3_000).unwrap();
        // The run cannot be recorded: the log of this bot is no file.
        let lost = Routine { bot: "ghost".into(), ..read.clone() };
        std::fs::create_dir(tmp.path().join("routines/ghost.jsonl")).unwrap();
        for limit in [None, Some("the limit of 10 runs a day is reached")] {
            assert!(begin_event_run(&mut routines, &lost, Some("e9"), vec![json!({ "id": "e9" })], limit, 4_000).is_err());
            // Back to the place of the store, not to the one read earlier.
            assert_eq!(cursor(&routines), None);
        }

        // Without anything in between, it goes back to where it was.
        routines.set_cursor(&routine.id, Some("e2"), 5_000).unwrap();
        assert!(begin_event_run(&mut routines, &lost, Some("e9"), Vec::new(), None, 6_000).is_err());
        assert_eq!(cursor(&routines), Some("e2".into()));
        // And a run that is recorded keeps the new place.
        begin_event_run(&mut routines, &read, Some("e9"), vec![json!({ "id": "e9" })], None, 7_000).unwrap();
        assert_eq!(cursor(&routines), Some("e9".into()));
        assert_eq!(routines.runs(&routine.id).len(), 1);

        // One that is gone has no place to go back to, and that is no panic.
        routines.delete(&routine.id, 8_000).unwrap();
        assert!(begin_event_run(&mut routines, &read, Some("e10"), Vec::new(), None, 9_000).is_err());
    }
}
