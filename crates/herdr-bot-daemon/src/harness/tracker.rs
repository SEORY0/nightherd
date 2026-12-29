//! What a session is at, kept in step with the events that tell of it. All
//! adapters share it, so that turns begin and end the same way in each.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::Sender;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::child::{Child, GRACE};
use super::{HarnessError, HarnessEvent, Outcome, SessionStatus, Stopped, clipped};

/// How often a harness that does not stop is asked again.
const ASK_AGAIN: Duration = Duration::from_millis(500);

/// `R` is what an adapter needs to answer a request for a decision.
pub struct Tracker<R> {
    events: Sender<HarnessEvent>,
    state: Mutex<State<R>>,
    changed: Condvar,
}

pub struct State<R> {
    pub status: SessionStatus,
    pub turn: Option<String>,
    /// Messages the harness was given and has not begun with.
    pub queued: BTreeSet<String>,
    /// Work that goes on without a turn.
    pub background: BTreeSet<String>,
    waiting: BTreeMap<String, R>,
    /// Text that has begun, in order.
    parts: Vec<(String, String)>,
    tools: BTreeSet<String>,
    /// The person stopped it, whatever the harness calls it.
    interrupting: bool,
}

impl<R> State<R> {
    pub fn at_rest(&self) -> bool {
        self.turn.is_none() && self.queued.is_empty() && self.background.is_empty()
    }
}

impl<R> Tracker<R> {
    pub fn new(events: Sender<HarnessEvent>) -> Self {
        let state = State {
            status: SessionStatus::Idle,
            turn: None,
            queued: BTreeSet::new(),
            background: BTreeSet::new(),
            waiting: BTreeMap::new(),
            parts: Vec::new(),
            tools: BTreeSet::new(),
            interrupting: false,
        };
        Self {
            events,
            state: Mutex::new(state),
            changed: Condvar::new(),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State<R>> {
        self.state.lock().unwrap()
    }

    /// Changes the state without an event.
    pub fn change<T>(&self, change: impl FnOnce(&mut State<R>) -> T) -> T {
        let changed = change(&mut self.state());
        self.changed.notify_all();
        changed
    }

    /// Always called with the state held, so that events have an order. Nobody
    /// listening is no error.
    fn emit(&self, event: HarnessEvent) {
        let _ = self.events.send(event);
    }

    fn set_status(&self, state: &mut State<R>, status: SessionStatus, detail: Option<String>) {
        if state.status != status || detail.is_some() {
            state.status = status;
            self.emit(HarnessEvent::Status { status, detail });
        }
        self.changed.notify_all();
    }

    /// Something to know about the work, which goes on as before.
    pub fn note(&self, detail: String) {
        let mut state = self.state();
        let status = state.status;
        self.set_status(&mut state, status, Some(detail));
    }

    /// Begins a turn for a message, unless one is under way.
    pub fn begin(&self, turn: &str) -> Result<(), HarnessError> {
        let mut state = self.state();
        match state.status {
            SessionStatus::Exited => return Err(HarnessError::Exited),
            _ if state.turn.is_some() => return Err(HarnessError::Busy),
            _ => {}
        }
        state.turn = Some(turn.to_owned());
        state.interrupting = false;
        self.emit(HarnessEvent::TurnStarted { turn: turn.into() });
        self.set_status(&mut state, SessionStatus::Working, None);
        Ok(())
    }

    pub fn accepted(&self, message_id: &str) {
        let _state = self.state();
        self.emit(HarnessEvent::Accepted {
            message_id: message_id.into(),
        });
    }

    pub fn delta(&self, part: &str, text: &str) {
        let mut state = self.state();
        match state.parts.iter_mut().find(|(id, _)| id == part) {
            Some((_, so_far)) => so_far.push_str(text),
            None => state.parts.push((part.into(), text.into())),
        }
        self.emit(HarnessEvent::TextDelta {
            part: part.into(),
            text: text.into(),
        });
    }

    /// `text` is all of the part, if the harness repeats it.
    pub fn text_done(&self, part: &str, text: Option<&str>) {
        let mut state = self.state();
        let place = state.parts.iter().position(|(id, _)| id == part);
        let so_far = place.map(|place| state.parts.remove(place).1);
        let text = text.map(str::to_owned).or(so_far).unwrap_or_default();
        if !text.is_empty() {
            let part = part.into();
            let partial = false;
            self.emit(HarnessEvent::TextDone { part, text, partial });
        }
    }

    /// Ends the parts that were written to; for protocols that don't say when.
    pub fn all_text_done(&self) {
        self.flush_text(&mut self.state(), false);
    }

    /// `partial`: they were not written to their end.
    fn flush_text(&self, state: &mut State<R>, partial: bool) {
        for (part, text) in state.parts.drain(..) {
            self.emit(HarnessEvent::TextDone { part, text, partial });
        }
    }

    pub fn tool_started(&self, call: &str, name: &str, args: serde_json::Value) {
        let mut state = self.state();
        if state.tools.insert(call.into()) {
            self.emit(HarnessEvent::ToolStarted {
                call: call.into(),
                name: name.into(),
                args,
            });
        }
    }

    pub fn tool_done(&self, call: &str, ok: bool, output: &str) {
        let mut state = self.state();
        if state.tools.remove(call) {
            self.emit(HarnessEvent::ToolDone {
                call: call.into(),
                ok,
                output: clipped(output),
            });
        }
    }

    /// `event` asks the person for a decision on `req`.
    pub fn ask(&self, req: &str, request: R, event: HarnessEvent) {
        let mut state = self.state();
        state.waiting.insert(req.into(), request);
        self.emit(event);
        self.set_status(&mut state, SessionStatus::Waiting, None);
    }

    /// Takes a request back that the harness no longer needs an answer to.
    pub fn withdraw(&self, req: &str) {
        self.settle(&mut self.state(), req);
    }

    /// The harness goes on with its work once nothing else waits.
    fn settle(&self, state: &mut State<R>, req: &str) {
        let settled = state.waiting.remove(req).is_some();
        if settled && state.waiting.is_empty() && state.status == SessionStatus::Waiting {
            self.set_status(state, SessionStatus::Working, None);
        }
    }

    /// Answers a request with what `answer` makes of it. On an error it still waits.
    pub fn decide<T>(
        &self,
        req: &str,
        answer: impl FnOnce(&R) -> Result<T, HarnessError>,
    ) -> Result<T, HarnessError> {
        let mut state = self.state();
        let request = state.waiting.get(req);
        let request = request.ok_or_else(|| HarnessError::NotWaiting(req.into()))?;
        let answer = answer(request)?;
        self.settle(&mut state, req);
        Ok(answer)
    }

    /// Everything that waits for the person, who is no longer asked.
    pub fn take_waiting(&self) -> Vec<R> {
        let waiting = std::mem::take(&mut self.state().waiting);
        waiting.into_values().collect()
    }

    pub fn usage(&self, input: u64, output: u64, cost_usd: Option<f64>) {
        let _state = self.state();
        self.emit(HarnessEvent::Usage {
            input,
            output,
            cost_usd,
        });
    }

    /// The harness made its conversation shorter.
    pub fn compacted(&self) {
        let _state = self.state();
        self.emit(HarnessEvent::Compacted);
    }

    /// Ends the turn, and with it whatever in it had no end of its own.
    pub fn end(&self, outcome: Outcome) {
        self.end_as(&mut self.state(), outcome);
    }

    fn end_as(&self, state: &mut State<R>, outcome: Outcome) {
        let Some(turn) = state.turn.take() else {
            return;
        };
        // A turn that ends well has said what it had to say.
        self.flush_text(state, !matches!(outcome, Outcome::Completed));
        for call in std::mem::take(&mut state.tools) {
            self.emit(HarnessEvent::ToolDone {
                call,
                ok: false,
                output: String::new(),
            });
        }
        state.waiting.clear();
        let outcome = match outcome {
            Outcome::Failed(_) if state.interrupting => Outcome::Interrupted,
            outcome => outcome,
        };
        let status = match outcome {
            Outcome::Failed(_) => SessionStatus::Error,
            _ => SessionStatus::Idle,
        };
        self.emit(HarnessEvent::TurnEnded { turn, outcome });
        self.set_status(state, status, None);
    }

    /// Its process has ended. `said` is what it left on stderr. Returns both in words.
    pub fn exited(&self, code: Option<i32>, said: &str) -> String {
        let mut state = self.state();
        let why = match (said, code) {
            ("", Some(code)) => format!("the harness ended with code {code}"),
            ("", None) => "the harness was ended".into(),
            (said, Some(code)) => format!("the harness ended with code {code}: {said}"),
            (said, None) => format!("the harness was ended: {said}"),
        };
        self.end_as(&mut state, Outcome::Failed(why.clone()));
        state.queued.clear();
        state.background.clear();
        self.set_status(&mut state, SessionStatus::Exited, None);
        self.emit(HarnessEvent::Exited { code });
        why
    }

    /// Whether `reached` became true in time, or the process ended.
    fn wait(&self, end: Instant, reached: impl Fn(&State<R>) -> bool) -> bool {
        let done = |state: &State<R>| state.status == SessionStatus::Exited || reached(state);
        let left = end.saturating_duration_since(Instant::now());
        let waited = self
            .changed
            .wait_timeout_while(self.state(), left, |state| !done(state));
        done(&waited.unwrap().0)
    }

    /// Has `ask` tell the harness to stop, again whenever something else came up,
    /// and returns once nothing runs. After `deadline` it ends the harness.
    pub fn interrupt(
        &self,
        child: &Child,
        deadline: Duration,
        ask: impl Fn(),
    ) -> Result<Stopped, HarnessError> {
        let end = Instant::now() + deadline;
        let begun = {
            let mut state = self.state();
            if state.status == SessionStatus::Exited || state.at_rest() {
                return Ok(Stopped::Idle);
            }
            state.interrupting = true;
            state.turn.clone()
        };
        let mut turn = begun;
        while Instant::now() < end {
            ask();
            // A turn that began meanwhile has not heard of it. Neither may one that
            // was just beginning, so it is told again after a while.
            let again = end.min(Instant::now() + ASK_AGAIN);
            self.wait(again, |state| state.at_rest() || state.turn != turn);
            let mut state = self.state();
            if state.status == SessionStatus::Exited {
                return Ok(Stopped::Killed);
            }
            if state.at_rest() {
                return Ok(Stopped::Turn);
            }
            state.interrupting = true;
            turn = state.turn.clone();
        }
        if child.stop(GRACE) {
            Ok(Stopped::Killed)
        } else {
            Err(HarnessError::StillRunning)
        }
    }
}
