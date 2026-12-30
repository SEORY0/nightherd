//! Subagents that run without a terminal: one session of a harness each,
//! behind the adapter of that harness (see `harness`), as a child of the
//! daemon. Any harness with an adapter can take a job this way. The others,
//! and those the person wants to watch, run in a terminal (see `subagents`).
//!
//! The job is the session's first message, and what it writes last is its
//! report. What it asks before it uses a tool goes through the same safety
//! review as its bot's requests, and what is left for the person is a card
//! in the chat of its bot that says which subagent asks. A question it asks
//! the person shows there too, and the answer goes back into its session.
//! Nothing a subagent says decides any of that: its session has an endpoint
//! of its own, where only the few operations of a subagent are taken.
//!
//! A subagent has less than its bot: the job, a folder, the apps that the
//! job was given, and no persona, memory or other tools.
//!
//! A session lives in the daemon. One that was under way when the daemon
//! stopped is over: its job fails with that reason, and is not begun again.

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

use super::sessions::{Asker, SESSION_CALLER, SESSION_VARIABLE, failed};
use super::subagents::clip;
use super::{Reply, Service, ServiceError};
use crate::config::{Autonomy, BotConfig, Driver};
use crate::harness::acp::AcpAdapter;
use crate::harness::registry::{Harness, Verification};
use crate::harness::{
    self, Decision, HarnessAdapter, HarnessEvent, McpServer, Session, SessionSpec, SessionStatus,
};
use crate::ipc::{ENDPOINT_VARIABLE, SessionEndpoint};
use crate::replies;
use crate::settings::{Settings, Subagents};
use crate::store::{Event, Message, State, preview};
use crate::tasks::{Task, TaskState};
use crate::timeline::{Kind as EntryKind, NewEntry, bot_conv};
use crate::work;

/// Of a report, in the card of its job; `task show` has all of it.
const MAX_SHOWN_BYTES: usize = 2_000;
/// What a job is told when the person answered something else than its question.
const UNANSWERED: &str = "[nightherd] The person did not pick an answer to your question. Go on without it as far as you can, and \
                          name it as an open point in your report.";

/// The session of a subagent.
pub(super) struct Job {
    /// The job's id.
    pub(super) id: String,
    /// The bot it works for: where its cards are.
    pub(super) bot: String,
    pub(super) title: String,
    /// Shows that a caller is of this session.
    key: String,
    /// Where what runs in the session asks the daemon, as this subagent.
    endpoint: Mutex<Option<SessionEndpoint>>,
    session: Box<dyn Session>,
    events: Mutex<Receiver<HarnessEvent>>,
    /// Never held while the store is waited for.
    state: Mutex<JobState>,
}

#[derive(Default)]
struct JobState {
    /// The texts it wrote, in order, by their parts.
    parts: Vec<(String, String)>,
    /// What was refused (`review::fingerprint`): asked again, it is refused
    /// without another question.
    denied: HashSet<u64>,
    /// How often the reviewing model was asked.
    reviews: u32,
    /// Its questions to the person that have no answer yet.
    asked: Vec<String>,
    /// The daemon ends it, so its end is no failure.
    closing: bool,
    /// The person's answer was put into the turn it was at. A harness that
    /// cannot take one in ends that turn and begins the next with it, which
    /// is no failure either.
    redirected: bool,
    /// What the person decided about a call that it no longer waited for,
    /// while it was at work: told once its turn ends, as its next message.
    notices: Vec<String>,
    /// The turn that such a word began, until it ends.
    told: Option<String>,
    /// That turn was seen to begin. Until then, a turn that ends is one from
    /// before it, whose end was still on its way when the word was sent.
    begun: bool,
    /// Its last turn is over and its report is being taken. A word that
    /// comes meanwhile is kept, and what was allowed with it too: it is told
    /// if the report cannot be taken, and goes with the job otherwise.
    reporting: bool,
    /// A yes that it was told of is held for a turn that took the place of
    /// one cut off for the person's answer. It stays held while such turns
    /// are cut off in turn, until one of them ends by itself.
    holding: bool,
}

/// What the end of a turn means for its job.
struct TurnEnd {
    /// The last text it wrote in that turn.
    said: Option<String>,
    /// It still waits for the person's answer to a question.
    asks: bool,
    closing: bool,
    /// The person's answer was put into this turn.
    redirected: bool,
    /// The turn that a word of the daemon's began is still under way.
    told: bool,
    /// A yes that it was told of holds past this turn.
    held: bool,
}

impl JobState {
    /// Takes in the end of a turn. The next turn's words are its own.
    fn turn_ended(&mut self, turn: &str, outcome: &harness::Outcome) -> TurnEnd {
        let redirected = std::mem::take(&mut self.redirected);
        // The turn that a word of the daemon's began is over, or one after
        // it: a harness that cannot take the person's answer in ends that
        // turn and begins the next with it, which is the one that ends in
        // the report. Only a turn from before the word leaves it standing.
        let cut = redirected && *outcome == harness::Outcome::Interrupted;
        let known = self.told.is_some();
        let over = self.begun || self.told.as_deref() == Some(turn);
        if known && over {
            self.told = None;
            self.begun = false;
        }
        // Cut off for the answer before it could act on the word: a yes that
        // it was told of holds for the answer's turn, and for the one that
        // takes its place when that is cut off for another answer too.
        let carried = std::mem::take(&mut self.holding);
        let held = (known && (!over || cut)) || (carried && cut);
        self.holding = held && cut;
        let last = self
            .parts
            .iter()
            .rev()
            .find(|(_, text)| !text.trim().is_empty());
        let said = last.map(|(_, text)| text.trim().to_owned());
        self.parts.clear();
        TurnEnd {
            said,
            asks: !self.asked.is_empty(),
            closing: self.closing,
            redirected,
            told: self.told.is_some(),
            held,
        }
    }

    /// Keeps a word for it. `None` when the daemon ends it: nobody is left
    /// to tell. Otherwise whether it only waits for the person's answer, and
    /// can be told at once. While its report is taken the word is only kept:
    /// see [`Self::report_failed`].
    fn keep(&mut self, text: &str) -> Option<bool> {
        if self.closing {
            return None;
        }
        self.notices.push(text.to_owned());
        Some(!self.reporting && !self.asked.is_empty())
    }

    /// Its report could not be taken: it is not over after all, and can
    /// still be told. Whether a word came for it meanwhile.
    fn report_failed(&mut self) -> bool {
        self.reporting = false;
        !self.notices.is_empty()
    }
}

impl Job {
    pub(super) fn session(&self) -> &dyn Session {
        self.session.as_ref()
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    /// Whether the same was refused before, and how often the reviewing model was asked.
    pub(super) fn stands(&self, fingerprint: u64) -> (bool, u32) {
        let state = self.state.lock().unwrap();
        (state.denied.contains(&fingerprint), state.reviews)
    }

    pub(super) fn reviewed(&self) {
        self.state.lock().unwrap().reviews += 1;
    }

    pub(super) fn refused(&self, fingerprint: u64) {
        self.state.lock().unwrap().denied.insert(fingerprint);
    }
}

#[derive(Default)]
pub(super) struct Jobs {
    live: Mutex<HashMap<String, Arc<Job>>>,
    /// What the card of each job shows, so that it is written only when it changes.
    shown: Mutex<HashMap<String, Value>>,
}

impl Service {
    /// The session of a subagent, if it runs.
    pub(super) fn job(&self, id: &str) -> Option<Arc<Job>> {
        self.jobs.live.lock().unwrap().get(id).cloned()
    }

    /// The processes of the subagents' sessions, each with its job.
    pub(super) fn job_processes(&self) -> Vec<(String, u32)> {
        let live = self.jobs.live.lock().unwrap();
        let running = live
            .iter()
            .filter(|(_, job)| job.session.status() != SessionStatus::Exited);
        running
            .filter_map(|(id, job)| Some((id.clone(), job.session.pid()?)))
            .collect()
    }

    /// Whether a subagent works in a session now.
    pub(super) fn jobs_at_work(&self) -> bool {
        let live = self.jobs.live.lock().unwrap();
        live.values()
            .any(|job| job.session.status() == SessionStatus::Working)
    }

    /// How a job runs. `asked` is what was said for this job. Without it the
    /// person's setting counts, and by default the rule for a bot: without a
    /// terminal only where the harness was tried that way for real.
    pub(super) fn job_driver(
        &self,
        config: &BotConfig,
        asked: Option<Driver>,
        known: &[Harness],
    ) -> Result<Driver, ServiceError> {
        let harness = known.iter().find(|harness| harness.id == config.harness);
        let has_adapter =
            config.command.is_none() && harness.is_some_and(|harness| harness.structured.is_some());
        let invalid = |why: String| Err(ServiceError::new("invalid", why));
        match asked {
            Some(Driver::Terminal) => Ok(Driver::Terminal),
            // The person's own program, which they say is an ACP agent.
            Some(Driver::Acp) if config.command.is_some() => Ok(Driver::Acp),
            Some(_) if config.command.is_some() => invalid(
                "a command runs in a terminal, or as an ACP agent with the driver acp".into(),
            ),
            Some(_) if !has_adapter => {
                invalid(format!("{} can only run in a terminal", config.harness))
            }
            Some(driver) => Ok(driver),
            None => {
                let wanted = Settings::load(&self.home)
                    .map(|settings| settings.subagents)
                    .unwrap_or_default();
                let tried = harness.is_some_and(|harness| harness.verified == Verification::Live);
                let without = match wanted {
                    Subagents::Terminal => false,
                    Subagents::Adapter => has_adapter,
                    Subagents::Auto => has_adapter && tried,
                };
                // Only a daemon keeps sessions: what stands in for it starts terminals as before.
                Ok(if without && self.options.sessions {
                    Driver::Structured
                } else {
                    Driver::Terminal
                })
            }
        }
    }

    /// Gets the job into a session: opens one, and sends the job as its first message.
    pub(super) fn job_hand_over(&self, task: &Task, prompt: &str) -> Result<(), ServiceError> {
        let id = task.id.as_str();
        if !self.options.sessions {
            // Whoever stands in for the daemon keeps no sessions: the daemon takes it up.
            return Ok(());
        }
        // Counted before: a crash in between must not start programs forever.
        self.store()
            .tasks
            .change(id, self.now(), |t| t.attempts += 1)?;
        let job = match self.open_job(task) {
            Ok(job) => job,
            Err(e) => {
                let mut store = self.store();
                if store.tasks.find(id).is_some_and(|task| task.state.open()) {
                    store.tasks.change(id, self.now(), |t| {
                        t.error = Some(clip(e.message.clone(), 1_000))
                    })?;
                }
                return Ok(());
            }
        };
        {
            let mut store = self.store();
            // Stopped, or its bot deleted, while the session was opened.
            if !store.tasks.find(id).is_some_and(|task| task.state.open()) {
                drop(store);
                job.state.lock().unwrap().closing = true;
                let _ = job.session.close();
                return Ok(());
            }
            // Recorded first: sent twice is worse than having to look why nothing happens.
            store.tasks.change(id, self.now(), |t| {
                t.sent = true;
                t.state = TaskState::Running;
                t.error = None;
                t.progress = Some("Starting".into());
            })?;
        }
        self.jobs
            .live
            .lock()
            .unwrap()
            .insert(id.to_owned(), job.clone());
        if let Err(e) = job.session.send(id, prompt) {
            self.finish(
                id,
                TaskState::Failed,
                None,
                Some(format!("it could not be given the job: {e}")),
                true,
            )?;
        }
        self.job_shown(id);
        Ok(())
    }

    fn open_job(&self, task: &Task) -> Result<Arc<Job>, ServiceError> {
        let id = task.id.as_str();
        let known = self.harnesses()?;
        let harness = known.iter().find(|harness| harness.id == task.harness);
        let (argv, adapter): (Vec<String>, Box<dyn HarnessAdapter>) = match (&task.command, harness)
        {
            (Some(command), _) if task.driver == Some(Driver::Acp) => (
                command.clone(),
                Box::new(AcpAdapter {
                    sign_in: Vec::new(),
                }),
            ),
            (None, Some(harness)) => match (&harness.structured, harness.adapter()) {
                (Some(structured), Some(adapter)) => (structured.argv.clone(), adapter),
                _ => {
                    return Err(ServiceError::new(
                        "invalid",
                        format!("{} can only run in a terminal", harness.id),
                    ));
                }
            },
            (Some(_), _) => {
                return Err(ServiceError::new(
                    "invalid",
                    "a command runs in a terminal, or as an ACP agent with the driver acp",
                ));
            }
            (None, None) => {
                return Err(ServiceError::new(
                    "invalid",
                    format!("unknown harness {:?}", task.harness),
                ));
            }
        };
        // From the system: whoever knows it passes for this session.
        let key = crate::random::token()?;
        let caller = format!("{SESSION_CALLER}{id}:{key}");
        let mut env = self.options.session_env.clone();
        env.insert(SESSION_VARIABLE.into(), caller.clone());
        let mut own = BTreeMap::from([(SESSION_VARIABLE.to_owned(), caller)]);
        let endpoint = self.me.get().and_then(|me| {
            let opened = crate::random::token().and_then(|name| {
                SessionEndpoint::open(&self.home, me.clone(), id, &key, &name[..16])
            });
            // Without one it is still known by its process, where the system tells.
            opened
                .inspect_err(|e| {
                    eprintln!("nightherd-botd: no endpoint for the session of subagent {id}: {e}")
                })
                .ok()
        });
        if let Some(endpoint) = &endpoint {
            env.insert(ENDPOINT_VARIABLE.into(), endpoint.address().to_owned());
            own.insert(ENDPOINT_VARIABLE.into(), endpoint.address().to_owned());
        }
        let root = self.home.root().to_string_lossy().into_owned();
        // Only the tools of a subagent: `--job` (see `cli::mcp`).
        let mcp = McpServer {
            name: "herdr".into(),
            command: self.program.clone(),
            args: ["--home", &root, "mcp", id, "--job"]
                .map(String::from)
                .into(),
            env: own,
        };
        let args = match task.command {
            None => replies::job_session_args(&self.home, &task.harness, id, &task.plugins)?,
            Some(_) => Vec::new(),
        };
        let spec = SessionSpec {
            bot: id.to_owned(),
            harness: task.harness.clone(),
            argv,
            args,
            cwd: task.working_directory.clone(),
            model: task.model.clone(),
            // One whose job does not say asks about everything.
            autonomy: task.autonomy.unwrap_or(Autonomy::Ask),
            // It gets the job, and nothing of its bot's persona, memory or skills.
            // A routine's run is the bot itself, in a session of its own.
            prompt: match task.run {
                Some(_) => self.run_prompt(task),
                None => None,
            },
            mcp: Some(mcp),
            resume: None,
            env,
            files: self.home.sessions_dir().join("files"),
        };
        let (sender, events) = channel();
        let session = adapter.open(&spec, sender).map_err(failed)?;
        Ok(Arc::new(Job {
            id: id.to_owned(),
            bot: task.bot.clone(),
            title: task.title.clone(),
            key,
            endpoint: Mutex::new(endpoint),
            session,
            events: Mutex::new(events),
            state: Mutex::new(JobState::default()),
        }))
    }

    /// What the bot is told of who it is, for the session of a routine's run.
    /// Without it the run still has the routine's own words.
    fn run_prompt(&self, task: &Task) -> Option<harness::SystemPrompt> {
        let config = crate::registry::load(&self.home, &task.bot).ok()?;
        let text = self.context(&mut self.store(), &config).ok()?.text;
        if text.is_empty() {
            return None;
        }
        let file = crate::context::prompt_file(&self.home, &task.id, &text).ok()?;
        Some(harness::SystemPrompt { file, text })
    }

    /// The job was sent: notices when its session is gone without a report,
    /// and when a question it asked was closed without an answer.
    pub(super) fn job_follow(&self, task: &Task) -> Result<(), ServiceError> {
        let id = task.id.as_str();
        let Some(job) = self.job(id) else {
            // Its end may not have been taken in yet.
            self.pump();
            if self.store().tasks.get(id)?.state.open() {
                let why = "its program is gone without a report: the daemon stopped while it ran, or its session ended";
                self.finish(id, TaskState::Failed, None, Some(why.into()), true)?;
            }
            return Ok(());
        };
        // The person wrote something else instead of picking an answer: the
        // question is closed, and the job would wait forever.
        let closed: Vec<String> = {
            let store = self.store();
            let open: Vec<&Message> = store.open(&task.bot).collect();
            let state = job.state.lock().unwrap();
            let closed = state
                .asked
                .iter()
                .filter(|asked| !open.iter().any(|m| m.message_id == **asked));
            closed.cloned().collect()
        };
        if !closed.is_empty() && job.session.status() == SessionStatus::Idle {
            job.state
                .lock()
                .unwrap()
                .asked
                .retain(|asked| !closed.contains(asked));
            if job.state.lock().unwrap().asked.is_empty() {
                let turn = crate::store::new_message_id(self.now());
                if let Err(e) = job.session.send(&turn, UNANSWERED) {
                    eprintln!(
                        "nightherd-botd: cannot tell subagent {id} that its question has no answer: {e}"
                    );
                }
            }
        }
        self.job_waits(id);
        Ok(())
    }

    /// Ends the session of a job and all it started, and returns once that is
    /// done. Nothing it asked waits for the person any more.
    pub(super) fn job_end(&self, id: &str) -> Result<(), ServiceError> {
        self.job_approvals_expire(id);
        self.connector_approvals_expire_job(id);
        let job = self.jobs.live.lock().unwrap().remove(id);
        let ended = match &job {
            Some(job) => {
                job.state.lock().unwrap().closing = true;
                job.endpoint.lock().unwrap().take();
                // First its work: `interrupt` returns only once that has stopped.
                let stopped = match job.session.status() {
                    SessionStatus::Working | SessionStatus::Waiting => {
                        job.session.interrupt(harness::REDIRECT_WAIT).map(drop)
                    }
                    _ => Ok(()),
                };
                // Then its program. One that could not be stopped is ended here.
                let closed = job.session.close();
                stopped.and(closed).map_err(failed)
            }
            None => Ok(()),
        };
        if ended.is_ok() {
            let mut store = self.store();
            if store.tasks.find(id).is_some_and(|task| !task.cleaned) {
                store.tasks.change(id, self.now(), |t| t.cleaned = true)?;
            }
        }
        replies::forget(&self.home, id);
        let _ = std::fs::remove_file(
            self.home
                .sessions_dir()
                .join("files")
                .join(format!("{id}.mcp.json")),
        );
        self.job_shown(id);
        ended
    }

    /// When the daemon stops: their processes would end with it anyway.
    pub fn close_jobs(&self) {
        let jobs: Vec<_> = self.jobs.live.lock().unwrap().drain().collect();
        for (_, job) in jobs {
            job.state.lock().unwrap().closing = true;
            job.endpoint.lock().unwrap().take();
            if let Err(e) = job.session.close() {
                eprintln!("nightherd-botd: the session of subagent {}: {e}", job.id);
            }
        }
    }

    /// Takes in what the subagents' sessions said since the last look. Never
    /// called with the store held.
    pub(super) fn jobs_take_in(&self) {
        let live: Vec<Arc<Job>> = self.jobs.live.lock().unwrap().values().cloned().collect();
        for job in live {
            loop {
                let event = job.events.lock().unwrap().try_recv();
                let Ok(event) = event else { break };
                if let Err(e) = self.job_event(&job, event) {
                    eprintln!(
                        "nightherd-botd: the session of subagent {}: {}",
                        job.id, e.message
                    );
                }
            }
        }
    }

    fn job_event(&self, job: &Arc<Job>, event: HarnessEvent) -> Result<(), ServiceError> {
        let id = job.id.as_str();
        match event {
            HarnessEvent::Accepted { .. } => self.job_progress(id, "Working")?,
            HarnessEvent::TurnStarted { turn } => {
                {
                    // Turns begin and end in order: from the one that a word
                    // of the daemon's began, none that ends is from before it.
                    let mut state = job.state.lock().unwrap();
                    state.begun |= state.told.as_deref() == Some(turn.as_str());
                }
                self.job_progress(id, "Working")?
            }
            HarnessEvent::TextDone { part, text, .. } => {
                let line = text
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .map(|line| preview(line.trim()));
                {
                    let mut state = job.state.lock().unwrap();
                    match state.parts.iter_mut().find(|(known, _)| *known == part) {
                        Some((_, known)) => *known = text,
                        None => state.parts.push((part, text)),
                    }
                }
                if let Some(line) = line {
                    self.job_progress(id, &line)?;
                }
            }
            HarnessEvent::ToolStarted { name, .. } => {
                // As the person knows it: without the name of the daemon's server.
                let name = name.strip_prefix("mcp__herdr__").unwrap_or(&name);
                self.job_progress(id, &format!("Using {name}"))?;
            }
            HarnessEvent::ApprovalRequested {
                req,
                tool,
                args,
                reason,
            } => {
                self.approval_asked(&Asker::Job(job.clone()), req, tool, args, reason);
            }
            HarnessEvent::QuestionAsked { req, questions } => {
                self.job_question(job, &req, questions)
            }
            HarnessEvent::TurnEnded { turn, outcome } => {
                // Nobody waits for an answer on its tools any more.
                self.job_approvals_expire(id);
                let TurnEnd {
                    said,
                    asks,
                    closing,
                    redirected,
                    told,
                    held,
                } = job.state.lock().unwrap().turn_ended(&turn, &outcome);
                // What the person decided meanwhile is its next message: it
                // goes on with that, and reports when that turn ends.
                // Otherwise this was its last turn, said under the same lock:
                // what is decided from here on is not kept for it.
                let last = !asks && !told;
                let goes_on = !closing
                    && outcome == harness::Outcome::Completed
                    && self.job_told(job, last);
                // Its report is taken below. Until that is done, a late yes
                // may still come and be kept (see `job_tell`), so what was
                // allowed goes only once the report is in.
                let reports = !closing
                    && outcome == harness::Outcome::Completed
                    && !(asks || goes_on || told);
                if goes_on || held || reports {
                    // A yes that it was just told of holds for its next turn.
                    self.connector_cards_expire_job(id);
                } else {
                    self.connector_approvals_expire_job(id);
                }
                match outcome {
                    // Stopped by the daemon: whoever stopped it says how it ended.
                    _ if closing => {}
                    // It asked the person something, and goes on once they
                    // answered; or it is at the turn that a decision began.
                    harness::Outcome::Completed if asks || goes_on || told => self.job_waits(id),
                    harness::Outcome::Completed => {
                        let report =
                            said.unwrap_or_else(|| "(It ended its turn without a report.)".into());
                        let taken = self.take_report(id, replies::clipped(&report), false);
                        let kept = taken.is_err() && job.state.lock().unwrap().report_failed();
                        if kept {
                            // It is not over after all, and can still be told.
                            // What the person decided while the report was
                            // being taken was kept, and is its next message:
                            // a yes among it holds for that turn.
                            self.job_told(job, false);
                            self.job_waits(id);
                        } else {
                            // Over, and what was allowed for later goes with
                            // it; or nothing more is to be told.
                            self.connector_approvals_expire_job(id);
                        }
                        taken?;
                    }
                    // Cut off for the person's answer: it goes on with that.
                    harness::Outcome::Interrupted if redirected => self.job_waits(id),
                    harness::Outcome::Interrupted => {
                        let why = "its turn was cut off before it reported";
                        self.finish(id, TaskState::Failed, said, Some(why.into()), true)?;
                    }
                    harness::Outcome::Failed(why) => {
                        self.finish(
                            id,
                            TaskState::Failed,
                            said,
                            Some(format!("its turn ended in an error: {why}")),
                            true,
                        )?;
                    }
                }
                self.job_shown(id);
            }
            HarnessEvent::Exited { code } => {
                job.endpoint.lock().unwrap().take();
                {
                    let mut all = self.jobs.live.lock().unwrap();
                    if all.get(id).is_some_and(|known| Arc::ptr_eq(known, job)) {
                        all.remove(id);
                    }
                }
                self.job_approvals_expire(id);
                self.connector_approvals_expire_job(id);
                if !job.state.lock().unwrap().closing {
                    let how = code.map_or("its program was ended".to_owned(), |code| {
                        format!("its program ended with exit code {code}")
                    });
                    self.finish(
                        id,
                        TaskState::Failed,
                        None,
                        Some(format!("{how} without a report")),
                        true,
                    )?;
                }
                self.job_shown(id);
            }
            HarnessEvent::TextDelta { .. }
            | HarnessEvent::ToolDone { .. }
            | HarnessEvent::Status { .. }
            | HarnessEvent::Usage { .. }
            | HarnessEvent::Compacted => {}
        }
        Ok(())
    }

    /// Notes what a job is at, in a line, and shows it in its card.
    fn job_progress(&self, id: &str, progress: &str) -> Result<(), ServiceError> {
        {
            let mut store = self.store();
            let Some(task) = store.tasks.find(id) else {
                return Ok(());
            };
            if !task.state.open() || task.progress.as_deref() == Some(progress) {
                return Ok(());
            }
            store
                .tasks
                .change(id, self.now(), |t| t.progress = Some(progress.to_owned()))?;
        }
        self.job_shown(id);
        Ok(())
    }

    /// Says whether the job needs the person now: something it asked to be
    /// allowed, or a question, waits in the chat of its bot.
    pub(super) fn job_waits(&self, id: &str) {
        let Some(job) = self.job(id) else { return };
        let asks = !job.state.lock().unwrap().asked.is_empty();
        let waits = asks || self.job_approvals(id) > 0 || self.connector_approvals_job(id) > 0;
        let state = if waits {
            TaskState::Blocked
        } else {
            TaskState::Running
        };
        {
            let mut store = self.store();
            let known = store.tasks.find(id).map(|task| task.state);
            if !known.is_some_and(|known| known.open() && known != state) {
                return;
            }
            if let Err(e) = store.tasks.change(id, self.now(), |t| t.state = state) {
                eprintln!("nightherd-botd: cannot note that subagent {id} waits: {e}");
            }
        }
        self.job_shown(id);
    }

    /// A question that the harness of a subagent asks by itself becomes a
    /// card in the chat of its bot, as `ask_person` makes one. The harness is
    /// told to go on without the answer, which reaches it as a message.
    fn job_question(&self, job: &Arc<Job>, req: &str, questions: Vec<Value>) {
        let texts: Vec<String> = questions
            .iter()
            .filter_map(|asked| asked["question"].as_str().map(str::to_owned))
            .collect();
        let asked = super::choices::checked_questions(questions).and_then(|asked| {
            let mut ids = Vec::new();
            let mut store = self.store();
            for (question, choice) in asked {
                let (id, _) =
                    store.ask_for(&job.bot, Some(&job.id), None, &question, choice, self.now())?;
                ids.push(id);
            }
            Ok(ids)
        });
        let reason = match asked {
            Ok(ids) => {
                self.job_asked(job, &ids);
                replies::SHOWN.to_owned()
            }
            Err(e) => format!(
                "This question cannot be shown to the person: {}. Name it as an open point in your report.",
                e.message
            ),
        };
        let answers = texts
            .into_iter()
            .map(|question| (question, json!(reason)))
            .collect();
        let answered = job.session.decide(req, Decision::Answer(answers));
        let answered = answered.or_else(|_| {
            job.session.decide(
                req,
                Decision::Deny {
                    reason: Some(reason),
                },
            )
        });
        if let Err(e) = answered {
            eprintln!(
                "nightherd-botd: cannot answer a question of subagent {}: {e}",
                job.id
            );
        }
    }

    /// Questions of a job were recorded in the chat of its bot: their cards
    /// say whose they are, and the job waits for them.
    fn job_asked(&self, job: &Arc<Job>, ids: &[String]) {
        {
            let mut state = job.state.lock().unwrap();
            for id in ids {
                if !state.asked.contains(id) {
                    state.asked.push(id.clone());
                }
            }
        }
        for id in ids {
            let patch = json!({ "subagent": { "id": job.id, "title": job.title } });
            self.chat_update(&job.bot, &crate::timeline::message_entry(id), patch);
        }
        self.job_waits(&job.id);
    }

    /// `ask_person` of a subagent: the question shows in the chat of its bot,
    /// named as the subagent's, and the person's answer goes back to it.
    pub(super) fn job_asks(
        &self,
        task: &str,
        asked: Vec<(String, crate::store::Choice)>,
        id: impl Fn(usize) -> Option<String>,
    ) -> Reply {
        let Some(job) = self.job(task) else {
            let why = "only a subagent that runs without a terminal can ask the person this way; name it as an open point in your report";
            return Err(ServiceError::new("not_allowed", why));
        };
        let (mut choices, mut new) = (Vec::new(), false);
        {
            let mut store = self.store();
            for (n, (question, choice)) in asked.into_iter().enumerate() {
                let (id, recorded) =
                    store.ask_for(&job.bot, Some(task), id(n), &question, choice, self.now())?;
                new |= recorded;
                choices.push(id);
            }
        }
        self.job_asked(&job, &choices);
        Ok(json!({ "bot": job.bot, "task": task, "choices": choices, "duplicate": !new }))
    }

    /// The person answered a question that a subagent asked: the answer is
    /// the subagent's, and its bot is not given it. `false` when the
    /// subagent is gone, and the answer goes to its bot as any other.
    pub(super) fn job_answered(
        &self,
        task: &str,
        question: &str,
        answer: &Message,
        text: &str,
    ) -> bool {
        let Some(job) = self.job(task) else {
            return false;
        };
        let turn = crate::store::new_message_id(self.now());
        let at_work = matches!(
            job.session.status(),
            SessionStatus::Working | SessionStatus::Waiting
        );
        // Said before it is sent: the end of the turn may be taken in at once.
        job.state.lock().unwrap().redirected = at_work;
        let sent = match at_work {
            true => job.session.steer(&turn, text),
            false => job.session.send(&turn, text),
        };
        if let Err(e) = sent {
            job.state.lock().unwrap().redirected = false;
            eprintln!("nightherd-botd: cannot give subagent {task} the person's answer: {e}");
            return false;
        }
        job.state
            .lock()
            .unwrap()
            .asked
            .retain(|asked| asked != question);
        // On record as the person's word, and not one more message for the bot.
        let taken = self.store().change(
            &answer.bot,
            &answer.message_id,
            Event::Cancelled,
            self.now(),
            |m| {
                m.state = State::Cancelled;
                m.next_attempt_ms = None;
                m.last_error = Some(format!(
                    "given to the subagent {task} that asked, not to the bot"
                ));
            },
        );
        if let Err(e) = taken {
            eprintln!("nightherd-botd: the answer to subagent {task} also goes to its bot: {e}");
        }
        self.job_waits(task);
        true
    }

    /// Keeps a word of the daemon's for a subagent: what the person decided
    /// about a call that it no longer waits for. A turn under way is not cut
    /// off for it: it is the next message once that turn ends, and one that
    /// only waits for the person's answer gets it at once. `false` when the
    /// subagent is over: nobody is left to tell, and the word is dropped.
    /// While its report is being taken the word is kept: it goes with the
    /// job once the report is in, and is told if that fails.
    pub(super) fn job_tell(&self, task: &str, text: &str) -> bool {
        let Some(job) = self.job(task) else {
            return false;
        };
        let open = |task: &Task| task.state.open();
        if !self.store().tasks.find(task).is_some_and(open)
            || job.session.status() == SessionStatus::Exited
        {
            return false;
        }
        // Under the lock that the end of its last turn takes: either the
        // word is seen there and sent, or it is kept here until it is known
        // whether the report was taken.
        let Some(waits) = job.state.lock().unwrap().keep(text) else {
            return false;
        };
        // No turn of its own is about to end. If this cannot be sent, it
        // stays for the end of the turn that the person's answer begins.
        if waits && job.session.status() == SessionStatus::Idle {
            self.job_told(&job, false);
        }
        true
    }

    /// Sends a subagent that is at no turn what was kept for it, as one
    /// message. `false` when there was nothing, or it could not be sent:
    /// then it is still kept. With `last`, the caller takes its report when
    /// nothing was sent: that is noted in the same breath, so that nothing
    /// more is kept for a job that is about to be over.
    fn job_told(&self, job: &Arc<Job>, last: bool) -> bool {
        let turn = crate::store::new_message_id(self.now());
        let notices = {
            let mut state = job.state.lock().unwrap();
            // The turn of an earlier word is still under way: what came
            // since goes at its end.
            if state.told.is_some() {
                return false;
            }
            if state.notices.is_empty() {
                state.reporting = last;
                return false;
            }
            // Said before it is sent: the end of an earlier turn may be taken in meanwhile.
            state.told = Some(turn.clone());
            state.begun = false;
            std::mem::take(&mut state.notices)
        };
        if let Err(e) = job.session.send(&turn, &notices.join("\n\n")) {
            eprintln!(
                "nightherd-botd: cannot tell subagent {} what the person decided: {e}",
                job.id
            );
            let mut state = job.state.lock().unwrap();
            state.told = None;
            state.reporting = last;
            let later = std::mem::replace(&mut state.notices, notices);
            state.notices.extend(later);
            return false;
        }
        true
    }

    /// The card of a job in the chat of its bot: what it is, how it runs,
    /// where it stands, and its report once it is over. Written anew only
    /// when something of that changed.
    pub(super) fn job_shown(&self, id: &str) {
        let (task, turn) = {
            let store = self.store();
            let Some(task) = store.tasks.find(id).cloned() else {
                return;
            };
            let started = store
                .work
                .find(&work::task(id))
                .and_then(|work| work.parent.clone());
            let turn = started
                .as_deref()
                .and_then(work::turn_of)
                .filter(|(bot, _)| *bot == task.bot)
                .map(|(_, message)| message.to_owned());
            (task, turn)
        };
        // A routine's run is the bot itself, and has its own place in the chat.
        if task.run.is_some() {
            return;
        }
        let body = card(&task);
        {
            let mut shown = self.jobs.shown.lock().unwrap();
            if shown.get(id) == Some(&body) {
                return;
            }
            shown.insert(id.to_owned(), body.clone());
            if !task.state.open() {
                // Nothing changes about it any more.
                shown.remove(id);
            }
        }
        let entry = format!("job-{id}");
        let conv = bot_conv(&task.bot);
        match self.timeline.get(&conv, &entry) {
            Ok(Some(known)) if known.body == body => {}
            Ok(Some(_)) => self.chat_update(&task.bot, &entry, body),
            Ok(None) => {
                let new = NewEntry {
                    id: Some(entry),
                    author: format!("task:{id}"),
                    kind: EntryKind::System,
                    turn,
                    reply_to: None,
                    body,
                };
                self.chat_add(&task.bot, new);
            }
            Err(e) => eprintln!(
                "nightherd-botd: cannot show subagent {id} in the chat of {}: {e}",
                task.bot
            ),
        }
    }

    /// After a start: a subagent whose session was under way when the daemon
    /// stopped is over, and its bot is told so. It is not begun again.
    pub(super) fn jobs_recover(&self) {
        let cut: Vec<String> = {
            let store = self.store();
            let cut = store
                .tasks
                .all()
                .filter(|task| task.structured() && task.state.open() && task.sent);
            cut.map(|task| task.id.clone()).collect()
        };
        for id in cut {
            let why = "the daemon stopped while it ran; what it had done until then is done";
            if let Err(e) = self.finish(&id, TaskState::Failed, None, Some(why.into()), true) {
                eprintln!(
                    "nightherd-botd: cannot note the end of subagent {id}: {}",
                    e.message
                );
            }
        }
    }

    /// The job of a subagent that asks for one of the daemon's tools. An
    /// error for one that is over, or that runs in a terminal.
    pub(super) fn job_of(&self, task: &str) -> Result<Task, ServiceError> {
        let known = self.store().tasks.find(task).cloned();
        known.filter(|task| task.structured() && task.state.open()).ok_or_else(|| {
            ServiceError::new("not_allowed", "this subagent is over, or runs in a terminal: it has none of the daemon's tools")
        })
    }
}

/// What the card of a job says.
fn card(task: &Task) -> Value {
    let state = serde_json::to_value(task.state).unwrap_or_default();
    let word = state.as_str().unwrap_or_default();
    let who = if task.cloud.is_some() {
        "Coding agent in the cloud"
    } else if task.coding {
        "Coding agent"
    } else {
        "Subagent"
    };
    // A line for a window that knows nothing of this card.
    let mut text = format!("{who} \"{}\": {word}", task.title);
    let report = task
        .report
        .as_ref()
        .map(|report| clip(report.clone(), MAX_SHOWN_BYTES));
    let progress = task.progress.as_ref().filter(|_| task.state.open());
    if let Some(more) = task.error.as_ref().or(progress) {
        text.push_str(&format!(" ({more})"));
    }
    let mut body = json!({
        "type": "job", "task": task.id, "title": task.title, "harness": task.harness,
        "driver": task.driver.unwrap_or(Driver::Terminal), "coding": task.coding, "state": state, "text": text,
    });
    let more = [
        ("progress", progress.map(|progress| json!(progress))),
        ("report", report.map(|report| json!(report))),
        ("error", task.error.as_ref().map(|error| json!(error))),
        (
            "terminal",
            task.terminal.as_ref().map(|terminal| json!(terminal)),
        ),
        (
            "origin_conv",
            task.origin_conv.as_ref().map(|conv| json!(conv)),
        ),
        ("work_tree", task.work_tree.as_ref().map(|tree| json!(tree))),
    ];
    for (key, value) in more {
        if let Some(value) = value {
            body[key] = value;
        }
    }
    if task.cloud.is_some() {
        body["cloud"] = json!(true);
    }
    if task
        .report
        .as_ref()
        .is_some_and(|report| report.len() > MAX_SHOWN_BYTES)
    {
        body["report_clipped"] = json!(true);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::Outcome;

    /// A job that was told of a late yes in the turn `word`, which began.
    fn told() -> JobState {
        JobState {
            told: Some("word".into()),
            begun: true,
            ..JobState::default()
        }
    }

    #[test]
    fn a_late_yes_holds_while_the_turns_after_it_are_cut_off_for_answers() {
        let mut state = told();
        // The person answers a question: the turn of the word is cut off.
        state.redirected = true;
        let end = state.turn_ended("word", &Outcome::Interrupted);
        assert!(end.held && end.redirected && !end.told);
        // The turn that took its place is cut off for another answer, before
        // the call was made again; and the one after that too.
        for turn in ["answer-1", "answer-2"] {
            state.redirected = true;
            let end = state.turn_ended(turn, &Outcome::Interrupted);
            assert!(end.held, "{turn}");
        }
        // The turn that ends by itself had its chance: nothing is held past it.
        let end = state.turn_ended("answer-3", &Outcome::Completed);
        assert!(!end.held && !state.holding);
        // And nothing comes back with a later answer.
        state.redirected = true;
        assert!(!state.turn_ended("answer-4", &Outcome::Interrupted).held);
    }

    #[test]
    fn a_late_yes_is_held_only_for_turns_cut_off_for_an_answer() {
        // The turn of the word ends by itself: it could act on the word.
        let mut state = told();
        assert!(!state.turn_ended("word", &Outcome::Completed).held);
        // Cut off, but not for an answer: the job fails, and nothing is held.
        let mut state = told();
        state.redirected = true;
        assert!(state.turn_ended("word", &Outcome::Interrupted).held);
        assert!(!state.turn_ended("answer", &Outcome::Interrupted).held);
        // An answer that its harness took into the turn does not cut it off.
        let mut state = told();
        state.redirected = true;
        assert!(state.turn_ended("word", &Outcome::Interrupted).held);
        state.redirected = true;
        assert!(!state.turn_ended("answer", &Outcome::Completed).held);
        // A turn from before the word leaves the word standing, and held.
        let mut state = JobState {
            told: Some("word".into()),
            ..JobState::default()
        };
        let end = state.turn_ended("before", &Outcome::Completed);
        assert!(end.held && end.told && !state.holding);
        // Without a word there is nothing to hold.
        let mut state = JobState {
            redirected: true,
            ..JobState::default()
        };
        assert!(!state.turn_ended("any", &Outcome::Interrupted).held);
    }

    #[test]
    fn the_end_of_a_turn_says_what_was_written_last_and_clears_it() {
        let mut state = JobState::default();
        state.parts.push(("a".into(), "First".into()));
        state.parts.push(("b".into(), " Hello \n".into()));
        state.parts.push(("c".into(), "  ".into()));
        state.asked.push("q".into());
        let end = state.turn_ended("t", &Outcome::Completed);
        assert_eq!(end.said.as_deref(), Some("Hello"));
        assert!(end.asks && !end.closing && !end.redirected && state.parts.is_empty());
    }

    #[test]
    fn a_word_that_comes_while_the_report_is_taken_is_kept_until_that_failed() {
        let mut state = JobState {
            reporting: true,
            ..JobState::default()
        };
        // It is kept, so that what was allowed with it is not taken back; and
        // it is not sent at once, even to one with an open question.
        state.asked.push("q".into());
        assert_eq!(state.keep("The person allowed it."), Some(false));
        assert_eq!(state.notices, ["The person allowed it."]);
        // The report could not be taken: the job goes on, and is told.
        assert!(state.report_failed());
        assert!(!state.reporting);
        assert_eq!(state.notices, ["The person allowed it."]);
        assert_eq!(state.keep("And this."), Some(true));

        // Nothing came meanwhile: nothing is left to tell.
        let mut state = JobState {
            reporting: true,
            ..JobState::default()
        };
        assert!(!state.report_failed());
        // A job that only works is told at the end of its turn.
        assert_eq!(state.keep("Later."), Some(false));
        // One that the daemon ends has nobody left to tell.
        state.closing = true;
        assert_eq!(state.keep("Too late."), None);
        assert_eq!(state.notices, ["Later."]);
    }
}
