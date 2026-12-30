//! Routines: what a bot does by itself, at a time or when something happens.
//!
//! `<home>/.state/routines/<bot>.jsonl` has one line per change, each a whole
//! routine or a whole run as it stood afterwards. What is done about a run
//! follows from that alone (see `service::routines`), so a restart goes on
//! where it stopped. Unlike the other logs this one grows without anybody
//! doing anything, so old runs are dropped when it is opened.
//!
//! A routine goes on for good, or is bounded: by a number of runs
//! (`max_runs`; one for a single time), by a time (`expires_at`), or both.
//! One that reached its bound is `completed`, and stays to be looked at.
//! One that fails [`MAX_CONSECUTIVE_FAILURES`] times in a row is paused.
//!
//! Part of the store, whose lock guards the logs.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::PathBuf;

use crate::files::{append_line, read_lines, write_atomic};
use crate::paths::validate_bot_id;
use crate::schedule::{self, ExternalTrigger, When};
use crate::store::{create_private_dir, new_id};
use crate::tasks;
use crate::time;

/// What a bot answers when it has nothing to say.
pub const NOTHING_NEW: &str = "NOTHING_NEW";
/// Routines one bot can have, proposed ones included.
pub const MAX_ROUTINES: usize = 50;
/// Proposals of one bot that wait for the person.
pub const MAX_PROPOSED: usize = 5;
const MAX_PROMPT_BYTES: usize = 16_000;
const MAX_CHECK_BYTES: usize = 8_000;
pub const MAX_RETRIES: u32 = 5;
const MAX_GRACE_S: u64 = 86_400;
const MAX_COOLDOWN_S: u64 = 7 * 86_400;
const MAX_PER_DAY: u32 = 1_440;
/// Runs kept for each routine.
const KEPT_RUNS: usize = 100;
/// Runs that fail one after the other before a routine is paused.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// How long events from outside are gathered into one run, unless said otherwise.
pub const DEFAULT_DEBOUNCE_S: u64 = 5;
const MAX_DEBOUNCE_S: u64 = 600;
/// The least time between two starts of a routine that follows events
/// from outside, which are gathered before they start anything.
const MIN_EXTERNAL_COOLDOWN_S: u64 = 5;
const MAX_RUNS: u32 = 100_000;
/// Of the last report, for the next run to compare with.
pub const MAX_LAST_REPORT_BYTES: usize = 2_000;
const MAX_CURSOR_BYTES: usize = 500;
/// What `deliver_to` can say beside `room:<id>`.
pub const DELIVER_DM: &str = "dm";
pub const DELIVER_ORIGIN: &str = "origin";
pub const DELIVER_ROOM: &str = "room:";
/// A linked channel of a messenger, by the name of its link: `channel:<link>`.
pub const DELIVER_CHANNEL: &str = "channel:";

pub fn says_nothing(answer: &str) -> bool {
    answer.trim_matches(|c: char| !c.is_alphanumeric()) == NOTHING_NEW
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineState {
    /// By the bot. It does nothing until the person accepts it.
    Proposed,
    Active,
    Paused,
    /// It ran as often as it was to, or its time is over.
    Completed,
}

/// What a routine that follows events from outside waits for, as data: the
/// same as its `when` says in words, and how far it has read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerMeta {
    /// `slack.message`, `github.pr_opened`, `webhook`.
    pub kind: String,
    /// Whose inbox the events are in: `slack`, `github`, `mail`, `webhook`.
    pub source: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filter: BTreeMap<String, String>,
    /// The last event of that inbox that it dealt with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Events that come within so many seconds of each other are one run.
    #[serde(default = "default_debounce")]
    pub debounce_s: u64,
}

fn default_debounce() -> u64 {
    DEFAULT_DEBOUNCE_S
}

impl TriggerMeta {
    pub fn of(trigger: &ExternalTrigger) -> Self {
        Self {
            kind: trigger.kind(),
            source: trigger.source.clone(),
            filter: trigger.filter.clone(),
            cursor: None,
            debounce_s: DEFAULT_DEBOUNCE_S,
        }
    }
}

/// Where a routine was asked for: the conversation, and the entry in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineOrigin {
    pub conv: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routine {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub bot: String,
    pub name: String,
    /// What the bot is told each time.
    pub prompt: String,
    /// See `schedule`.
    pub when: String,
    pub time_zone: String,
    /// A shell script that decides whether a run is worth it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// How late a run may start after the machine or the daemon was off.
    pub grace_s: u64,
    /// More attempts after one that failed.
    pub retries: u32,
    /// In a new session each time, beside the bot's own.
    pub fresh: bool,
    /// Says nothing when nothing is new.
    pub quiet: bool,
    /// The person's screen says how each run ended.
    pub notify: bool,
    /// The least time between two starts.
    pub cooldown_s: u64,
    pub max_per_day: u32,
    pub state: RoutineState,
    /// Up to when its times were dealt with.
    pub since_ms: u64,
    /// The day of the last start in its time zone, and the starts on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    #[serde(default)]
    pub day_runs: u32,
    /// The person's screen was told of the proposal.
    #[serde(default)]
    pub told: bool,
    /// For one that follows events from outside; follows from `when`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<TriggerMeta>,
    /// Where it was asked for, when a bot made it in a conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RoutineOrigin>,
    /// Where its reports go: the chat with its bot when nothing or `dm` is
    /// said, `origin`, or `room:<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver_to: Option<String>,
    /// From when on it is over; see `schedule::parse_expiry`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// After so many runs it is over. Without it, it goes on for good.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    /// The runs that ended, well or not.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total_runs: u32,
    /// How many of the last of them failed, one after the other.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub consecutive_failures: u32,
    /// The start of what it last had to say, for the next run to compare with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// How a run ended, for what is counted of its routine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome<'a> {
    pub failed: bool,
    /// What it had to say, if it said anything new.
    pub report: Option<&'a str>,
}

impl Routine {
    /// Whether it ends by itself: after a number of runs, or at a time.
    pub fn bounded(&self) -> bool {
        self.max_runs.is_some() || self.expires_at.is_some()
    }

    /// When it is over, in epoch milliseconds.
    pub fn expires_ms(&self) -> Option<u64> {
        let zone = schedule::zone(&self.time_zone).ok()?;
        schedule::parse_expiry(self.expires_at.as_deref()?, &zone).ok()
    }

    /// It ran as often as it was to, or its time is over.
    pub fn over(&self, now: u64) -> bool {
        self.max_runs.is_some_and(|max| self.total_runs >= max) || self.expires_ms().is_some_and(|at| now >= at)
    }

    /// The runs it still has, for one that is bounded by them.
    pub fn runs_left(&self) -> Option<u32> {
        self.max_runs.map(|max| max.saturating_sub(self.total_runs))
    }

    /// The room its reports go to.
    pub fn deliver_room(&self) -> Option<&str> {
        self.deliver_to.as_deref()?.strip_prefix(DELIVER_ROOM)
    }

    /// The link of the channel its reports go to.
    pub fn deliver_channel(&self) -> Option<&str> {
        self.deliver_to.as_deref()?.strip_prefix(DELIVER_CHANNEL)
    }

    fn day(&self, now: u64) -> Option<String> {
        Some(schedule::day(now, &schedule::zone(&self.time_zone).ok()?).to_string())
    }

    /// How often it started on the present day.
    pub fn started_today(&self, now: u64) -> u32 {
        if self.day == self.day(now) { self.day_runs } else { 0 }
    }

    /// Checks everything a person or a bot can set.
    pub fn validate(&mut self) -> io::Result<()> {
        let when = When::parse(&self.when)?;
        schedule::zone(&self.time_zone)?;
        self.when = self.when.split_whitespace().collect::<Vec<_>>().join(" ");
        self.name = tasks::title(Some(self.name.clone()).filter(|n| !n.trim().is_empty()), &self.prompt)?;
        let within = |what: &str, value: u64, min: u64, max: u64| match (min..=max).contains(&value) {
            true => Ok(()),
            false => Err(invalid(format!("{what} goes from {min} to {max}"))),
        };
        within("grace (seconds)", self.grace_s, 0, MAX_GRACE_S)?;
        within("cooldown (seconds)", self.cooldown_s, 0, MAX_COOLDOWN_S)?;
        within("retries", self.retries.into(), 0, MAX_RETRIES.into())?;
        within("runs a day", self.max_per_day.into(), 1, MAX_PER_DAY.into())?;
        if matches!(when, When::Event(_)) {
            // Events come in bursts, and what the bot does can cause the next one.
            within("the cooldown of a routine that follows events (seconds)", self.cooldown_s, 10, MAX_COOLDOWN_S)?;
        }
        // What `when` says in words is the trigger; how far it read, and for
        // how long it gathers, is its own.
        self.trigger = match &when {
            When::External(trigger) => {
                let what = "the cooldown of a routine that follows events from outside (seconds)";
                within(what, self.cooldown_s, MIN_EXTERNAL_COOLDOWN_S, MAX_COOLDOWN_S)?;
                let known = self.trigger.take().filter(|known| known.source == trigger.source);
                let debounce_s = known.as_ref().map_or(DEFAULT_DEBOUNCE_S, |known| known.debounce_s);
                within("the time events are gathered for (seconds)", debounce_s, 0, MAX_DEBOUNCE_S)?;
                // The place in another inbox means nothing in this one.
                let cursor = known.and_then(|known| known.cursor).filter(|cursor| !cursor.is_empty());
                if cursor.as_ref().is_some_and(|cursor| cursor.len() > MAX_CURSOR_BYTES || cursor.chars().any(char::is_control)) {
                    return Err(invalid("that is no place in an inbox"));
                }
                Some(TriggerMeta { cursor, debounce_s, ..TriggerMeta::of(trigger) })
            }
            _ => None,
        };
        if self.max_runs.is_none() && when.is_once() {
            self.max_runs = Some(1);
        }
        if let Some(max) = self.max_runs {
            within("the runs it has", max.into(), 1, MAX_RUNS.into())?;
        }
        self.expires_at = self.expires_at.take().map(|at| at.trim().to_owned()).filter(|at| !at.is_empty());
        if let Some(at) = &self.expires_at {
            schedule::parse_expiry(at, &schedule::zone(&self.time_zone)?)?;
        }
        let printable = |text: &str| !text.trim().is_empty() && text.len() <= 200 && !text.chars().any(char::is_control);
        let unprintable = |origin: &RoutineOrigin| !printable(&origin.conv) || origin.entry.as_ref().is_some_and(|entry| !printable(entry));
        if self.origin.as_ref().is_some_and(unprintable) {
            return Err(invalid("the conversation a routine comes from needs an id of printable text"));
        }
        self.deliver_to = self.deliver_to.take().map(|to| to.trim().to_owned()).filter(|to| !to.is_empty());
        match self.deliver_to.as_deref() {
            None | Some(DELIVER_DM) => {}
            Some(DELIVER_ORIGIN) if self.origin.is_some() => {}
            Some(DELIVER_ORIGIN) => return Err(invalid("it was made in no conversation that its reports could go back to")),
            Some(to) => match (to.strip_prefix(DELIVER_ROOM), to.strip_prefix(DELIVER_CHANNEL)) {
                (Some(room), _) => validate_bot_id(room)
                    .map_err(|_| invalid(format!("invalid room id {room:?}: use 1-64 letters, digits, '-' or '_'")))?,
                // A link is named as a connection's links are: no blanks, nothing that is not printed.
                (_, Some(link)) => validate_bot_id(link)
                    .map_err(|_| invalid(format!("invalid channel link {link:?}: use the name of a link, 1-64 letters, digits, '-' or '_'")))?,
                _ => return Err(invalid(format!("reports go to \"dm\", \"origin\", \"room:<id>\" or \"channel:<link>\", not to {to:?}"))),
            },
        }
        if self.last_report.as_ref().is_some_and(|report| report.len() > MAX_LAST_REPORT_BYTES) {
            self.last_report = self.last_report.take().map(|report| clip(&report, MAX_LAST_REPORT_BYTES));
        }
        if self.prompt.trim().is_empty() || self.prompt.len() > MAX_PROMPT_BYTES || self.prompt.contains('\0') {
            return Err(invalid(format!("a routine needs a prompt of at most {MAX_PROMPT_BYTES} bytes")));
        }
        self.check = self.check.take().filter(|check| !check.trim().is_empty());
        if self.check.as_ref().is_some_and(|check| check.len() > MAX_CHECK_BYTES || check.contains('\0')) {
            return Err(invalid(format!("a check has at most {MAX_CHECK_BYTES} bytes; put more into a script file")));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Schedule,
    Event,
    /// The person asked for it.
    Person,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// To be checked and started, or started again after a failure.
    Due,
    /// Waits for the bot to be idle.
    Queued,
    Running,
    Done,
    Failed,
    /// It did not start, and `error` says why.
    Skipped,
}

impl RunState {
    pub fn open(self) -> bool {
        matches!(self, RunState::Due | RunState::Queued | RunState::Running)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub routine: String,
    pub bot: String,
    pub cause: Cause,
    /// When it should have started.
    pub due_at: String,
    /// What happened, for an event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<Value>,
    /// All the events from outside that it stands for, when they came together.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<Value>,
    /// Where its report went: `dm`, `origin`, or `room:<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_to: Option<String>,
    pub state: RunState,
    /// Counts from 1.
    pub attempt: u32,
    /// It started something, and counts for the day.
    #[serde(default)]
    pub counted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_ms: Option<u64>,
    /// What the check printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// The message to the bot, or the job of a fresh run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// The start of what the bot answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// Its harness did not say that the answer is the one to this run alone.
    #[serde(default)]
    pub unsure: bool,
    /// There was nothing new.
    #[serde(default)]
    pub nothing_new: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// How often in a row it was skipped for the same reason.
    pub count: u32,
    /// The person's screen is still to be told how it ended.
    #[serde(default)]
    pub tell: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Record {
    Routine(Routine),
    Run(Run),
    Deleted(String),
    /// A run that another one stands for.
    Merged { routine: String, run: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct Line {
    at: String,
    #[serde(flatten)]
    record: Record,
}

pub struct Routines {
    dir: PathBuf,
    routines: BTreeMap<String, Routine>,
    /// Per routine, oldest first.
    runs: HashMap<String, Vec<Run>>,
}

impl Routines {
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        create_private_dir(&dir)?;
        let mut routines = Self { dir, routines: BTreeMap::new(), runs: HashMap::new() };
        for entry in fs::read_dir(&routines.dir)? {
            let name = entry?.file_name();
            let Some(bot) = name.to_str().and_then(|name| name.strip_suffix(".jsonl")) else {
                continue;
            };
            if validate_bot_id(bot).is_ok() {
                let mut lines = 0;
                read_lines(&routines.path(bot), |line| {
                    let line: Line = serde_json::from_slice(line)?;
                    routines.apply(line.record);
                    lines += 1;
                    Ok(())
                })?;
                routines.compact(bot, lines)?;
            }
        }
        Ok(routines)
    }

    fn path(&self, bot: &str) -> PathBuf {
        self.dir.join(format!("{bot}.jsonl"))
    }

    fn apply(&mut self, record: Record) {
        match record {
            Record::Routine(routine) => drop(self.routines.insert(routine.id.clone(), routine)),
            Record::Deleted(id) => {
                self.routines.remove(&id);
                self.runs.remove(&id);
            }
            Record::Merged { routine, run } => {
                if let Some(runs) = self.runs.get_mut(&routine) {
                    runs.retain(|known| known.id != run);
                }
            }
            Record::Run(run) => {
                let runs = self.runs.entry(run.routine.clone()).or_default();
                match runs.iter_mut().rfind(|known| known.id == run.id) {
                    Some(known) => *known = run,
                    None => runs.push(run),
                }
                let old = runs.len().saturating_sub(KEPT_RUNS);
                runs.drain(..old);
            }
        }
    }

    /// Writes the log anew once most of it is history nobody can see.
    fn compact(&self, bot: &str, lines: usize) -> io::Result<()> {
        let of = self.of(bot);
        let records = of.flat_map(|routine| {
            let runs = self.runs(&routine.id).iter().cloned().map(Record::Run);
            [Record::Routine(routine.clone())].into_iter().chain(runs)
        });
        let records: Vec<_> = records.collect();
        if lines <= records.len() * 4 + 100 {
            return Ok(());
        }
        let mut text = Vec::new();
        for record in records {
            let at = match &record {
                Record::Routine(routine) => routine.updated_at.clone(),
                Record::Run(run) => run.updated_at.clone(),
                Record::Deleted(_) | Record::Merged { .. } => String::new(),
            };
            serde_json::to_writer(&mut text, &Line { at, record })?;
            text.push(b'\n');
        }
        write_atomic(&self.path(bot), &text)
    }

    /// On an error neither the file nor memory changed.
    fn append(&mut self, bot: &str, record: Record, now: u64) -> io::Result<()> {
        let line = Line { at: time::rfc3339(now), record };
        append_line(&self.path(bot), &serde_json::to_vec(&line)?)?;
        self.apply(line.record);
        Ok(())
    }

    /// Oldest first: ids begin with the time.
    pub fn all(&self) -> impl DoubleEndedIterator<Item = &Routine> {
        self.routines.values()
    }

    pub fn of<'a>(&'a self, bot: &'a str) -> impl DoubleEndedIterator<Item = &'a Routine> {
        self.all().filter(move |r| r.bot == bot)
    }

    pub fn find(&self, id: &str) -> Option<&Routine> {
        self.routines.get(id)
    }

    pub fn get(&self, id: &str) -> io::Result<&Routine> {
        self.find(id).ok_or_else(|| missing("routine", id))
    }

    /// Records a new one, or returns the one made under the same key, with
    /// `true`. A bot that proposes the same again gets the first one too.
    pub fn add(&mut self, mut routine: Routine, now: u64) -> io::Result<(Routine, bool)> {
        resolve(&mut routine, now)?;
        routine.validate()?;
        let same = |r: &&Routine| {
            (routine.client_id.is_some() && r.client_id == routine.client_id)
                || (r.state == RoutineState::Proposed
                    && routine.state == RoutineState::Proposed
                    && (&r.prompt, &r.when, &r.check) == (&routine.prompt, &routine.when, &routine.check))
        };
        if let Some(known) = self.of(&routine.bot).find(same) {
            return Ok((known.clone(), true));
        }
        let full = |what: String| io::Error::new(io::ErrorKind::ResourceBusy, what);
        if self.of(&routine.bot).count() >= MAX_ROUTINES {
            return Err(full(format!("{} already has {MAX_ROUTINES} routines", routine.bot)));
        }
        let proposed = self.of(&routine.bot).filter(|r| r.state == RoutineState::Proposed).count();
        if routine.state == RoutineState::Proposed && proposed >= MAX_PROPOSED {
            return Err(full(format!("{proposed} proposals already wait for the person")));
        }
        routine.id = new_id('r', now);
        routine.created_at = time::rfc3339(now);
        routine.since_ms = now;
        self.save(routine, now).map(|routine| (routine, false))
    }

    /// Changes a routine; nothing changes on an error.
    pub fn change(&mut self, id: &str, now: u64, change: impl FnOnce(&mut Routine)) -> io::Result<Routine> {
        let mut routine = self.get(id)?.clone();
        change(&mut routine);
        resolve(&mut routine, now)?;
        routine.validate()?;
        self.save(routine, now)
    }

    /// A run of it ended: counts it, keeps what it said for the next one,
    /// and ends or pauses the routine when that follows. A bounded one that
    /// had its runs is completed; one that failed
    /// [`MAX_CONSECUTIVE_FAILURES`] times in a row is paused, which the
    /// caller sees by its state before and after, and tells once.
    pub fn record_outcome(&mut self, id: &str, outcome: Outcome, now: u64) -> io::Result<Routine> {
        self.change(id, now, |routine| {
            routine.total_runs = routine.total_runs.saturating_add(1);
            routine.consecutive_failures = if outcome.failed { routine.consecutive_failures.saturating_add(1) } else { 0 };
            if let Some(report) = outcome.report.filter(|report| !report.trim().is_empty()) {
                routine.last_report = Some(clip(report.trim(), MAX_LAST_REPORT_BYTES));
            }
            if routine.state != RoutineState::Active {
                return;
            }
            if routine.over(now) {
                routine.state = RoutineState::Completed;
            } else if routine.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                routine.state = RoutineState::Paused;
            }
        })
    }

    /// Nothing failed lately: for one that the person turns on again.
    pub fn reset_failures(&mut self, id: &str, now: u64) -> io::Result<Routine> {
        self.change(id, now, |routine| routine.consecutive_failures = 0)
    }

    /// Keeps what a run had to say, without counting anything.
    pub fn set_last_report(&mut self, id: &str, report: Option<&str>, now: u64) -> io::Result<Routine> {
        let report = report.map(str::trim).filter(|report| !report.is_empty());
        self.change(id, now, |routine| routine.last_report = report.map(|report| clip(report, MAX_LAST_REPORT_BYTES)))
    }

    /// Up to which event of its inbox a routine dealt with what came.
    /// Nothing changes for one that follows no events from outside.
    pub fn set_cursor(&mut self, id: &str, cursor: Option<&str>, now: u64) -> io::Result<Routine> {
        let routine = self.get(id)?;
        match &routine.trigger {
            Some(trigger) if trigger.cursor.as_deref() != cursor => self.change(id, now, |routine| {
                if let Some(trigger) = &mut routine.trigger {
                    trigger.cursor = cursor.map(str::to_owned);
                }
            }),
            _ => Ok(routine.clone()),
        }
    }

    /// Ends a routine that is on. `false` when it was not on.
    pub fn complete(&mut self, id: &str, now: u64) -> io::Result<bool> {
        if self.get(id)?.state != RoutineState::Active {
            return Ok(false);
        }
        self.change(id, now, |routine| routine.state = RoutineState::Completed)?;
        Ok(true)
    }

    /// Ends the routines that are on and over: their time passed, or they
    /// had their runs. Returns them as they are now.
    pub fn complete_over(&mut self, now: u64) -> io::Result<Vec<Routine>> {
        let over: Vec<String> = self.all().filter(|r| r.state == RoutineState::Active && r.over(now)).map(|r| r.id.clone()).collect();
        let mut ended = Vec::new();
        for id in over {
            ended.push(self.change(&id, now, |routine| routine.state = RoutineState::Completed)?);
        }
        Ok(ended)
    }

    fn save(&mut self, mut routine: Routine, now: u64) -> io::Result<Routine> {
        routine.updated_at = time::rfc3339(now);
        self.append(&routine.bot.clone(), Record::Routine(routine.clone()), now)?;
        Ok(routine)
    }

    pub fn delete(&mut self, id: &str, now: u64) -> io::Result<()> {
        let bot = self.get(id)?.bot.clone();
        self.append(&bot, Record::Deleted(id.to_owned()), now)
    }

    /// Of one routine, oldest first.
    pub fn runs(&self, routine: &str) -> &[Run] {
        self.runs.get(routine).map_or(&[], Vec::as_slice)
    }

    pub fn all_runs(&self) -> impl Iterator<Item = &Run> {
        self.runs.values().flatten()
    }

    pub fn run(&self, id: &str) -> io::Result<&Run> {
        self.all_runs().find(|run| run.id == id).ok_or_else(|| missing("run", id))
    }

    pub fn add_run(&mut self, routine: &Routine, cause: Cause, due: u64, event: Option<Value>, now: u64) -> io::Result<Run> {
        self.save_run(new_run(routine, cause, due, event, now), now)
    }

    /// A run for events from outside that came together. The first of them
    /// is its `event`, as for a run that one event began.
    pub fn add_event_run(&mut self, routine: &Routine, due: u64, events: Vec<Value>, now: u64) -> io::Result<Run> {
        let mut run = new_run(routine, Cause::Event, due, events.first().cloned(), now);
        run.events = events;
        self.save_run(run, now)
    }

    /// Something was started for a run, which counts for the day.
    pub fn count(&mut self, id: &str, now: u64) -> io::Result<()> {
        self.change(id, now, |routine| {
            routine.day_runs = routine.started_today(now) + 1;
            routine.day = routine.day(now);
        })?;
        Ok(())
    }

    /// Records that a time or an event passed without a run.
    pub fn skip(&mut self, routine: &Routine, cause: Cause, due: u64, why: &str, now: u64) -> io::Result<()> {
        self.save_skipped(new_run(routine, cause, due, None, now), why, now)
    }

    /// The same for a run that was begun already.
    pub fn skip_run(&mut self, id: &str, why: &str, now: u64) -> io::Result<()> {
        let run = self.run(id)?.clone();
        self.save_skipped(run, why, now)
    }

    /// The same reason again and again is one line in the history.
    fn save_skipped(&mut self, mut run: Run, why: &str, now: u64) -> io::Result<()> {
        run.state = RunState::Skipped;
        run.error = Some(why.to_owned());
        let begun = self.runs(&run.routine).iter().any(|known| known.id == run.id);
        let before = self.runs(&run.routine).iter().rfind(|known| known.id != run.id);
        let same = before.filter(|b| (b.state, b.cause, &b.error) == (run.state, run.cause, &run.error)).cloned();
        let Some(before) = same else {
            return self.save_run(run, now).map(drop);
        };
        if begun {
            let merged = Record::Merged { routine: run.routine.clone(), run: run.id.clone() };
            self.append(&run.bot, merged, now)?;
        }
        self.save_run(Run { count: before.count + 1, due_at: run.due_at, ..before }, now).map(drop)
    }

    pub fn change_run(&mut self, id: &str, now: u64, change: impl FnOnce(&mut Run)) -> io::Result<Run> {
        let mut run = self.run(id)?.clone();
        change(&mut run);
        self.save_run(run, now)
    }

    fn save_run(&mut self, mut run: Run, now: u64) -> io::Result<Run> {
        run.updated_at = time::rfc3339(now);
        self.append(&run.bot.clone(), Record::Run(run.clone()), now)?;
        Ok(run)
    }

    pub fn forget_bot(&mut self, bot: &str) -> io::Result<()> {
        let gone: Vec<_> = self.of(bot).map(|r| r.id.clone()).collect();
        for id in gone {
            self.apply(Record::Deleted(id));
        }
        match fs::remove_file(self.path(bot)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn new_run(routine: &Routine, cause: Cause, due: u64, event: Option<Value>, now: u64) -> Run {
    Run {
        id: new_id('u', now),
        routine: routine.id.clone(),
        bot: routine.bot.clone(),
        cause,
        due_at: time::rfc3339(due),
        event,
        events: Vec::new(),
        delivered_to: None,
        state: RunState::Due,
        attempt: 1,
        next_attempt_ms: None,
        check: None,
        message_id: None,
        task: None,
        answer: None,
        nothing_new: false,
        error: None,
        count: 1,
        tell: false,
        counted: false,
        unsure: false,
        created_at: time::rfc3339(now),
        updated_at: String::new(),
    }
}

/// Writes `in 20m` and `at 09:00` out as the time they come to, counted
/// from now, so that the routine means the same after a restart.
fn resolve(routine: &mut Routine, now: u64) -> io::Result<()> {
    // A time zone that is none is said by `validate`.
    if let Ok(zone) = schedule::zone(&routine.time_zone) {
        routine.when = schedule::resolve_once(&routine.when, now, &zone)?;
    }
    Ok(())
}

/// The start of a text, cut where a character ends.
fn clip(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn missing(what: &str, id: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no {what} {id:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routine() -> Routine {
        Routine {
            id: String::new(),
            client_id: None,
            bot: "ada".into(),
            name: String::new(),
            prompt: "Look at the build".into(),
            when: "every  1h".into(),
            time_zone: "UTC".into(),
            check: Some(" ".into()),
            grace_s: 3600,
            retries: 1,
            fresh: false,
            quiet: false,
            notify: true,
            cooldown_s: 0,
            max_per_day: 10,
            state: RoutineState::Active,
            since_ms: 0,
            day: None,
            day_runs: 0,
            told: false,
            trigger: None,
            origin: None,
            deliver_to: None,
            expires_at: None,
            max_runs: None,
            total_runs: 0,
            consecutive_failures: 0,
            last_report: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn settings_are_checked_and_tidied() {
        let mut fine = routine();
        fine.validate().unwrap();
        assert_eq!((fine.name.as_str(), fine.when.as_str(), fine.check), ("Look at the build", "every 1h", None));
        let refused = |change: fn(&mut Routine)| {
            let mut routine = routine();
            change(&mut routine);
            assert!(routine.validate().is_err(), "{routine:?}");
        };
        refused(|r| r.when = "soon".into());
        refused(|r| r.time_zone = "Mars/Base".into());
        refused(|r| r.prompt = " ".into());
        refused(|r| r.name = "two\nlines".into());
        refused(|r| r.retries = 6);
        refused(|r| r.max_per_day = 0);
        refused(|r| r.grace_s = 86_401);
        // Nothing keeps one that follows events from causing them but this.
        refused(|r| r.when = "on done of bob".into());
    }

    #[test]
    fn the_log_is_replayed_and_kept_short() {
        let tmp = tempfile::tempdir().unwrap();
        let open = || Routines::open(tmp.path().join("routines")).unwrap();
        let lines = || fs::read_to_string(tmp.path().join("routines/ada.jsonl")).unwrap().lines().count();
        let mut routines = open();
        let (made, _) = routines.add(routine(), 5).unwrap();
        let gone = routines.add(routine(), 6).unwrap().0;
        routines.delete(&gone.id, 7).unwrap();
        for n in 0..300 {
            let run = routines.add_run(&made, Cause::Schedule, n, None, n).unwrap();
            routines.change_run(&run.id, n, |run| run.state = RunState::Done).unwrap();
        }
        routines.count(&made.id, 5).unwrap();
        for n in 0..5 {
            routines.skip(&made, Cause::Schedule, n, "off", n).unwrap();
        }
        assert_eq!((routines.runs(&made.id).len(), routines.runs(&made.id).last().unwrap().count), (KEPT_RUNS, 5));
        let before = lines();
        let known = open();
        assert!(lines() < before / 4, "{before} lines became {}", lines());
        for again in [known, open()] {
            let known: Vec<_> = again.all().collect();
            assert_eq!((known.len(), &known[0].id, known[0].day_runs), (1, &made.id, 1));
            assert_eq!(again.runs(&made.id), routines.runs(&made.id));
        }
    }

    #[test]
    fn what_bounds_a_routine_and_where_it_reports_is_checked() {
        let checked = |change: fn(&mut Routine)| {
            let mut routine = routine();
            change(&mut routine);
            routine.validate().map(|()| routine)
        };
        let refused = |change: fn(&mut Routine)| assert!(checked(change).is_err());
        // Without a bound it goes on for good.
        let plain = checked(|_| ()).unwrap();
        assert!(!plain.bounded() && !plain.over(u64::MAX) && plain.runs_left().is_none() && plain.trigger.is_none());

        let bounded = checked(|r| r.max_runs = Some(3)).unwrap();
        assert!(bounded.bounded() && !bounded.over(0));
        assert_eq!(bounded.runs_left(), Some(3));
        refused(|r| r.max_runs = Some(0));
        refused(|r| r.max_runs = Some(100_001));
        // A single time is one run, unless more are said.
        assert_eq!(checked(|r| r.when = "at 2026-12-31 09:00".into()).unwrap().max_runs, Some(1));
        let twice = checked(|r| (r.when, r.max_runs) = ("at 2026-12-31 09:00".into(), Some(2))).unwrap();
        assert_eq!(twice.max_runs, Some(2));
        // A time from now has to be written out first, which `add` does.
        refused(|r| r.when = "in 20m".into());
        refused(|r| r.when = "at 09:00".into());

        let day = checked(|r| r.expires_at = Some(" 2026-12-31 ".into())).unwrap();
        assert_eq!(day.expires_at.as_deref(), Some("2026-12-31"));
        let end = time::parse("2026-12-31T23:59:59.999Z").unwrap();
        assert_eq!(day.expires_ms(), Some(end));
        assert!(day.bounded() && !day.over(end - 1) && day.over(end));
        // On its own clock.
        let seoul = checked(|r| (r.expires_at, r.time_zone) = (Some("2026-12-31 09:00".into()), "Asia/Seoul".into())).unwrap();
        assert_eq!(seoul.expires_ms(), time::parse("2026-12-31T00:00:00.000Z"));
        assert!(checked(|r| r.expires_at = Some("2026-12-31T09:00:00Z".into())).is_ok());
        assert_eq!(checked(|r| r.expires_at = Some("  ".into())).unwrap().expires_at, None);
        refused(|r| r.expires_at = Some("soon".into()));
        refused(|r| r.expires_at = Some("2026-02-30".into()));

        for to in ["dm", "room:team", "room:ops_2", " dm ", "channel:eng", "channel:ops-2"] {
            let mut routine = routine();
            routine.deliver_to = Some(to.into());
            routine.validate().unwrap();
            assert_eq!(routine.deliver_to.as_deref(), Some(to.trim()));
        }
        assert_eq!(checked(|r| r.deliver_to = Some("room:team".into())).unwrap().deliver_room(), Some("team"));
        assert_eq!(checked(|r| r.deliver_to = Some("dm".into())).unwrap().deliver_room(), None);
        let to_channel = checked(|r| r.deliver_to = Some("channel:eng".into())).unwrap();
        assert_eq!((to_channel.deliver_channel(), to_channel.deliver_room()), (Some("eng"), None));
        assert_eq!(checked(|r| r.deliver_to = Some(" ".into())).unwrap().deliver_to, None);
        let bad = ["room:", "room:a/b", "room:../x", "room:two words", "slack:#general", "everyone", "mail:a@b.c", "Room:team"];
        for to in bad.into_iter().chain(["channel:", "channel:two words", "channel:a\tb", "channel:../x", "channel:#general", "Channel:eng"]) {
            let mut routine = routine();
            routine.deliver_to = Some(to.into());
            assert!(routine.validate().is_err(), "{to}");
        }
        // Back to where it was asked for, if it was asked for somewhere.
        refused(|r| r.deliver_to = Some("origin".into()));
        let origin = |conv: &str, entry: Option<&str>| Some(RoutineOrigin { conv: conv.into(), entry: entry.map(str::to_owned) });
        let mut back = routine();
        (back.deliver_to, back.origin) = (Some("origin".into()), origin("bot:ada", Some("m-1")));
        back.validate().unwrap();
        for bad in [origin("", None), origin("a\nb", None), origin("bot:ada", Some("")), origin(&"x".repeat(201), None)] {
            let mut routine = routine();
            routine.origin = bad;
            assert!(routine.validate().is_err(), "{:?}", routine.origin);
        }
    }

    #[test]
    fn a_routine_that_follows_events_from_outside_says_so_as_data() {
        let outside = |when: &str, cooldown_s: u64| {
            let mut routine = routine();
            (routine.when, routine.cooldown_s) = (when.into(), cooldown_s);
            routine.validate().map(|()| routine)
        };
        let made = outside("on  slack.message in #releases  contains=deploy", 5).unwrap();
        assert_eq!(made.when, "on slack.message in #releases contains=deploy");
        let trigger = made.trigger.clone().unwrap();
        assert_eq!((trigger.kind.as_str(), trigger.source.as_str(), trigger.cursor, trigger.debounce_s), ("slack.message", "slack", None, 5));
        assert_eq!(trigger.filter, BTreeMap::from([("channel".to_owned(), "releases".to_owned()), ("contains".to_owned(), "deploy".to_owned())]));
        let hook = outside("on webhook deploy", 60).unwrap().trigger.unwrap();
        assert_eq!((hook.kind.as_str(), hook.source.as_str(), hook.filter.get("name").map(String::as_str)), ("webhook", "webhook", Some("deploy")));
        // They come in bursts too, but are gathered first: 5 seconds are enough.
        assert!(outside("on github.pr_opened repo=me/app", 4).is_err());
        assert!(outside("on github.pr_opened repo=me/app", 0).is_err());
        assert!(outside("on github.pr_opened repo=me/app", 5).is_ok());
        assert!(outside("on github.pr_opened repo=me/app", 10).is_ok());
        // What happens to terminals keeps its own rule.
        assert!(outside("on done of bob", 9).is_err() && outside("on done of bob", 10).is_ok());
        assert!(outside("on done of bob", 10).unwrap().trigger.is_none());

        // How far it read and how long it gathers stay when the filter changes.
        let mut read = made.clone();
        let known = read.trigger.as_mut().unwrap();
        (known.cursor, known.debounce_s) = (Some("e-1".into()), 30);
        known.filter.insert("made".into(), "up".into());
        read.when = "on slack.message in #ops".into();
        read.validate().unwrap();
        let trigger = read.trigger.clone().unwrap();
        assert_eq!((trigger.cursor.as_deref(), trigger.debounce_s), (Some("e-1"), 30));
        assert_eq!(trigger.filter, BTreeMap::from([("channel".to_owned(), "ops".to_owned())]));
        // Another source has another inbox, where that place means nothing.
        read.when = "on mail.received from=@bank.com".into();
        read.validate().unwrap();
        let trigger = read.trigger.clone().unwrap();
        assert_eq!((trigger.kind.as_str(), trigger.cursor, trigger.debounce_s), ("mail.received", None, 5));
        // On a clock again, nothing of it is left.
        read.when = "every 1h".into();
        read.validate().unwrap();
        assert_eq!(read.trigger, None);
        // A trigger that `when` does not say is none.
        let mut made_up = routine();
        made_up.trigger = made.trigger.clone();
        made_up.validate().unwrap();
        assert_eq!(made_up.trigger, None);
        let mut long = made.clone();
        long.trigger.as_mut().unwrap().debounce_s = 601;
        assert!(long.validate().is_err());
        let mut none = made.clone();
        none.trigger.as_mut().unwrap().debounce_s = 0;
        assert!(none.validate().is_ok());
    }

    #[test]
    fn routines_and_runs_from_before_read_as_they_were() {
        // As Phase 23 wrote them.
        let old = r#"{"id":"r-1","bot":"ada","name":"Build","prompt":"Look","when":"every 1h","time_zone":"UTC","grace_s":3600,"retries":1,
            "fresh":false,"quiet":false,"notify":true,"cooldown_s":0,"max_per_day":10,"state":"active","since_ms":5,"day_runs":2,
            "created_at":"a","updated_at":"b"}"#;
        let routine: Routine = serde_json::from_str(old).unwrap();
        assert_eq!((routine.trigger.clone(), routine.origin.clone(), routine.deliver_to.clone()), (None, None, None));
        assert_eq!((routine.expires_at.clone(), routine.max_runs, routine.total_runs), (None, None, 0));
        assert_eq!((routine.consecutive_failures, routine.last_report.clone()), (0, None));
        // And what is not set is not written.
        let written = serde_json::to_value(&routine).unwrap();
        for key in ["trigger", "origin", "deliver_to", "expires_at", "max_runs", "total_runs", "consecutive_failures", "last_report"] {
            assert!(written.get(key).is_none(), "{key}");
        }
        let run = r#"{"id":"u-1","routine":"r-1","bot":"ada","cause":"schedule","due_at":"a","state":"done","attempt":1,"count":1,
            "created_at":"a","updated_at":"b"}"#;
        let run: Run = serde_json::from_str(run).unwrap();
        assert!(run.events.is_empty() && run.delivered_to.is_none());
        let written = serde_json::to_value(&run).unwrap();
        assert!(written.get("events").is_none() && written.get("delivered_to").is_none());

        assert_eq!(serde_json::to_value(RoutineState::Completed).unwrap(), "completed");
        assert_eq!(serde_json::from_str::<RoutineState>("\"completed\"").unwrap(), RoutineState::Completed);
        // A trigger without its own settings gathers for the usual time.
        let trigger: TriggerMeta = serde_json::from_str(r#"{"kind":"webhook","source":"webhook"}"#).unwrap();
        assert_eq!((trigger.debounce_s, trigger.cursor, trigger.filter.len()), (DEFAULT_DEBOUNCE_S, None, 0));
        let mut full = routine.clone();
        full.trigger = Some(TriggerMeta { cursor: Some("e-9".into()), debounce_s: 12, ..trigger });
        (full.origin, full.max_runs, full.total_runs) = (Some(RoutineOrigin { conv: "bot:ada".into(), entry: None }), Some(3), 2);
        let again: Routine = serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert_eq!(again, full);
    }

    #[test]
    fn a_time_from_now_is_written_out_when_the_routine_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let mut routines = Routines::open(tmp.path().join("routines")).unwrap();
        let now = time::parse("2026-12-30T10:15:00.000Z").unwrap();
        let mut soon = routine();
        (soon.when, soon.time_zone) = ("in 20m".into(), "Asia/Seoul".into());
        let (soon, _) = routines.add(soon, now).unwrap();
        assert_eq!((soon.when.as_str(), soon.max_runs), ("at 2026-12-30 19:35", Some(1)));
        let zone = schedule::zone("Asia/Seoul").unwrap();
        assert_eq!(When::parse(&soon.when).unwrap().next(soon.since_ms, &zone), Some(now + 20 * 60_000));
        let mut morning = routine();
        morning.when = "at 09:00".into();
        let (morning, _) = routines.add(morning, now).unwrap();
        assert_eq!(morning.when, "at 2026-12-31 09:00");
        // Much later, another change leaves the time where it was.
        let later = now + 30 * 86_400_000;
        let renamed = routines.change(&soon.id, later, |r| r.name = "Later".into()).unwrap();
        assert_eq!(renamed.when, "at 2026-12-30 19:35");
        // A new time counts from when it is said.
        let moved = routines.change(&soon.id, later, |r| r.when = "in 2h".into()).unwrap();
        assert_eq!(moved.when, "at 2027-01-29 21:15");
        assert!(routines.change(&soon.id, later, |r| r.when = "in 5s".into()).is_err());
        assert_eq!(routines.get(&soon.id).unwrap().when, "at 2027-01-29 21:15");
        // And it is what a restart reads.
        let again = Routines::open(tmp.path().join("routines")).unwrap();
        assert_eq!(again.get(&morning.id).unwrap(), routines.get(&morning.id).unwrap());
        assert_eq!(again.get(&soon.id).unwrap().when, "at 2027-01-29 21:15");
    }

    #[test]
    fn runs_are_counted_and_end_or_pause_their_routine() {
        let tmp = tempfile::tempdir().unwrap();
        let mut routines = Routines::open(tmp.path().join("routines")).unwrap();
        let (well, badly) = (Outcome { failed: false, report: None }, Outcome { failed: true, report: None });

        // Bounded by runs: over after the last of them, however it ended.
        let mut thrice = routine();
        thrice.max_runs = Some(3);
        let (thrice, _) = routines.add(thrice, 5).unwrap();
        let first = routines.record_outcome(&thrice.id, Outcome { failed: false, report: Some("  Build is green.  ") }, 6).unwrap();
        assert_eq!((first.total_runs, first.runs_left(), first.state), (1, Some(2), RoutineState::Active));
        assert_eq!(first.last_report.as_deref(), Some("Build is green."));
        // A run with nothing new leaves what the last one said.
        let second = routines.record_outcome(&thrice.id, badly, 7).unwrap();
        assert_eq!((second.total_runs, second.consecutive_failures, second.state), (2, 1, RoutineState::Active));
        assert_eq!(second.last_report.as_deref(), Some("Build is green."));
        let third = routines.record_outcome(&thrice.id, badly, 8).unwrap();
        assert_eq!((third.total_runs, third.runs_left(), third.state), (3, Some(0), RoutineState::Completed));
        assert!(!routines.complete(&thrice.id, 9).unwrap());

        // A single time is over after its one run.
        let mut once = routine();
        once.when = "at 2026-12-31 09:00".into();
        let (once, _) = routines.add(once, 5).unwrap();
        assert_eq!(routines.record_outcome(&once.id, well, 6).unwrap().state, RoutineState::Completed);

        // Three failures in a row pause one that goes on; fewer do not.
        let (flaky, _) = routines.add(routine(), 5).unwrap();
        for (outcome, failures, state) in [
            (badly, 1, RoutineState::Active),
            (badly, 2, RoutineState::Active),
            (well, 0, RoutineState::Active),
            (badly, 1, RoutineState::Active),
            (badly, 2, RoutineState::Active),
            (badly, 3, RoutineState::Paused),
        ] {
            let now = routines.record_outcome(&flaky.id, outcome, 6).unwrap();
            assert_eq!((now.consecutive_failures, now.state), (failures, state));
        }
        assert_eq!(routines.get(&flaky.id).unwrap().total_runs, 6);
        // A run that was under way when it was paused does not turn it on, or end it.
        assert_eq!(routines.record_outcome(&flaky.id, well, 7).unwrap().state, RoutineState::Paused);
        let on = routines.change(&flaky.id, 8, |r| (r.state, r.consecutive_failures) = (RoutineState::Active, 2)).unwrap();
        assert_eq!(routines.reset_failures(&on.id, 9).unwrap().consecutive_failures, 0);

        // What it said is kept short, and cut where a character ends.
        let long = "가".repeat(1_000);
        let kept = routines.set_last_report(&flaky.id, Some(&long), 9).unwrap().last_report.unwrap();
        assert_eq!((kept.len(), kept.chars().count()), (1_998, 666));
        let kept = routines.record_outcome(&flaky.id, Outcome { failed: false, report: Some(&long) }, 9).unwrap();
        assert_eq!(kept.last_report.unwrap().len(), 1_998);
        assert_eq!(routines.set_last_report(&flaky.id, Some(" "), 9).unwrap().last_report, None);
        assert!(routines.record_outcome("r-none", well, 9).is_err());

        // Bounded by time: over once it passed, without a run.
        let mut dated = routine();
        dated.expires_at = Some("2026-12-31".into());
        let (dated, _) = routines.add(dated, 5).unwrap();
        let end = dated.expires_ms().unwrap();
        assert!(routines.complete_over(end - 1).unwrap().is_empty());
        let over = routines.complete_over(end).unwrap();
        assert_eq!(over.iter().map(|r| (r.id.as_str(), r.state)).collect::<Vec<_>>(), [(dated.id.as_str(), RoutineState::Completed)]);
        assert!(routines.complete_over(end + 1).unwrap().is_empty());
        // Neither one that is paused, nor one that waits to be accepted.
        let mut waits = routine();
        (waits.expires_at, waits.state, waits.prompt) = (Some("2026-12-31".into()), RoutineState::Proposed, "Other".into());
        let (waits, _) = routines.add(waits, 5).unwrap();
        assert!(routines.complete_over(end + 1).unwrap().is_empty());
        assert_eq!(routines.get(&waits.id).unwrap().state, RoutineState::Proposed);
        assert!(routines.complete(&on.id, 9).unwrap() && !routines.complete(&on.id, 9).unwrap());

        // All of it is what a restart reads.
        let again = Routines::open(tmp.path().join("routines")).unwrap();
        for id in [&thrice.id, &once.id, &flaky.id, &dated.id, &waits.id] {
            assert_eq!(again.get(id).unwrap(), routines.get(id).unwrap());
        }
    }

    #[test]
    fn a_routine_keeps_its_place_in_the_inbox_and_runs_keep_their_events() {
        let tmp = tempfile::tempdir().unwrap();
        let mut routines = Routines::open(tmp.path().join("routines")).unwrap();
        let mut outside = routine();
        (outside.when, outside.cooldown_s) = ("on github.pr_opened repo=me/app".into(), 5);
        let (outside, _) = routines.add(outside, 5).unwrap();
        let lines = || fs::read_to_string(tmp.path().join("routines/ada.jsonl")).unwrap().lines().count();
        let read = routines.set_cursor(&outside.id, Some("e-2"), 6).unwrap();
        assert_eq!(read.trigger.as_ref().unwrap().cursor.as_deref(), Some("e-2"));
        // The same place again writes nothing.
        let before = lines();
        routines.set_cursor(&outside.id, Some("e-2"), 7).unwrap();
        assert_eq!(lines(), before);
        assert_eq!(routines.set_cursor(&outside.id, None, 8).unwrap().trigger.unwrap().cursor, None);
        // One on a clock has no place to keep.
        let (clock, _) = routines.add(routine(), 5).unwrap();
        assert_eq!(routines.set_cursor(&clock.id, Some("e-2"), 6).unwrap().trigger, None);
        assert!(routines.set_cursor("r-none", Some("e-2"), 6).is_err());

        let events = vec![serde_json::json!({"id": "e-1", "payload": {"title": "One"}}), serde_json::json!({"id": "e-2"})];
        let run = routines.add_event_run(&outside, 9, events.clone(), 9).unwrap();
        assert_eq!((run.cause, run.event.as_ref(), &run.events), (Cause::Event, events.first(), &events));
        let told = routines.change_run(&run.id, 10, |run| run.delivered_to = Some("room:team".into())).unwrap();
        let again = Routines::open(tmp.path().join("routines")).unwrap();
        assert_eq!(again.run(&run.id).unwrap(), &told);
        assert_eq!(again.get(&outside.id).unwrap().trigger, routines.get(&outside.id).unwrap().trigger);
    }
}
