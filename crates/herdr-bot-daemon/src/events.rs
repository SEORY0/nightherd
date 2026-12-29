//! What happens in the conversations, for a chat that shows it while it
//! happens: `events.since` waits here for the next events.
//!
//! The events of one run of the daemon are numbered from 1 and kept in memory,
//! the newest few thousand of them. A cursor names the run and the last event
//! its holder has seen. One from another run, or from before what is still
//! kept, cannot be continued from: the answer says `reset`, and the client
//! loads the timelines again.
//!
//! Beside the events, this keeps what each conversation is at right now: its
//! status, the turn under way and the text that is being written. It changes
//! under the same lock as the events are added, so that [`Events::snapshot`]
//! gives a cursor and the state that belongs to exactly that cursor.
//!
//! Nothing here is written to disk. What lasts is in `timeline`.

use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// The longest that `events.since` waits. Clients give up after 30 seconds.
pub const MAX_WAIT: Duration = Duration::from_secs(20);
/// So many events are kept at most, and so many bytes of them.
const MAX_EVENTS: usize = 4096;
const MAX_BYTES: usize = 8 * 1024 * 1024;
/// So many events go into one answer. The rest comes with the next request.
const MAX_BATCH: usize = 256;
/// How long a waiting request sleeps before it looks again.
const TICK: Duration = Duration::from_millis(25);
/// The text of a part that is being written is kept up to this for those who
/// open the chat meanwhile. The finished part has all of it.
const MAX_LIVE_TEXT: usize = 256 * 1024;

pub struct Events {
    /// Tells the cursors of this run from those of any other.
    run: String,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The number of the newest event; 0 before the first.
    last: u64,
    /// The events that are kept, oldest first, each with its size.
    kept: VecDeque<(u64, Value, usize)>,
    bytes: usize,
    live: HashMap<String, Live>,
    /// When somebody last waited for events.
    listened: Option<Instant>,
}

/// What a conversation is at.
#[derive(Clone, Default)]
struct Live {
    /// The last `status` event, without what every event has.
    status: Option<Value>,
    turn: Option<Turn>,
    stopping: bool,
}

#[derive(Clone)]
struct Turn {
    id: String,
    started_at: String,
    /// The text that is being written, by its parts, in order.
    parts: Vec<(String, String)>,
}

/// What `events.since` answers.
#[derive(Debug, Default)]
pub struct Batch {
    /// Where to go on from.
    pub cursor: String,
    pub events: Vec<Value>,
    /// The cursor that was given cannot be continued from.
    pub reset: bool,
}

impl Events {
    pub fn new(run: String) -> Self {
        Self {
            run,
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn cursor_of(&self, number: u64) -> String {
        format!("{}-{number}", self.run)
    }

    /// The number in a cursor of this run.
    fn number(&self, cursor: &str) -> Option<u64> {
        let (run, number) = cursor.rsplit_once('-')?;
        (run == self.run).then(|| number.parse().ok())?
    }

    /// The cursor after the newest event.
    pub fn cursor(&self) -> String {
        self.cursor_of(self.state.lock().unwrap().last)
    }

    /// Adds an event of `kind` to the conversation `conv` and wakes whoever
    /// waits. `fields` is an object with what this kind of event has; `cursor`,
    /// `conv`, `type` and `at` are put beside it.
    pub fn emit(&self, conv: &str, kind: &str, at: &str, fields: Value) {
        let mut state = self.state.lock().unwrap();
        state.last += 1;
        let number = state.last;
        note(state.live.entry(conv.to_owned()).or_default(), kind, at, &fields);
        let mut event = Map::new();
        event.insert("cursor".into(), json!(self.cursor_of(number)));
        event.insert("conv".into(), json!(conv));
        event.insert("type".into(), json!(kind));
        event.insert("at".into(), json!(at));
        if let Value::Object(fields) = fields {
            event.extend(fields);
        }
        let event = Value::Object(event);
        let size = event.to_string().len();
        state.bytes += size;
        state.kept.push_back((number, event, size));
        while state.kept.len() > MAX_EVENTS || (state.bytes > MAX_BYTES && state.kept.len() > 1) {
            if let Some((_, _, size)) = state.kept.pop_front() {
                state.bytes -= size;
            }
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Takes `keys` out of what the kept events say of the entry `id` of a
    /// conversation: out of the entry itself and out of what changed about
    /// it. For what the person deleted, which nobody is told again.
    pub fn redact(&self, conv: &str, id: &str, keys: &[&str]) {
        let mut state = self.state.lock().unwrap();
        let mut freed = 0;
        for (_, event, size) in state.kept.iter_mut().filter(|(_, event, _)| event["conv"] == conv) {
            let body = match event["type"].as_str() {
                Some("entry") if event["entry"]["id"] == id => event["entry"]["body"].as_object_mut(),
                Some(_) if event["id"] == id => event["body"].as_object_mut(),
                _ => None,
            };
            let Some(body) = body else { continue };
            if keys.iter().filter(|key| body.remove(**key).is_some()).count() > 0 {
                let now = event.to_string().len();
                freed += size.saturating_sub(now);
                *size = now;
            }
        }
        state.bytes = state.bytes.saturating_sub(freed);
    }

    /// The conversation is gone: nothing is known of it any more.
    pub fn forget(&self, conv: &str) {
        self.state.lock().unwrap().live.remove(conv);
    }

    /// The cursor now, and what the conversation is at as of that cursor:
    /// `status` with what the last `status` event said, `turn` (the id of the
    /// one under way, or null), `started_at`, `parts` (the text being written,
    /// as `{part, text}`) and `stopping`.
    pub fn snapshot(&self, conv: &str) -> (String, Value) {
        let state = self.state.lock().unwrap();
        let live = state.live.get(conv).cloned().unwrap_or_default();
        let parts = |turn: &Turn| -> Vec<Value> {
            let parts = turn.parts.iter();
            parts
                .map(|(part, text)| json!({ "part": part, "text": text }))
                .collect()
        };
        let live = json!({
            "status": live.status,
            "turn": live.turn.as_ref().map(|turn| &turn.id),
            "started_at": live.turn.as_ref().map(|turn| &turn.started_at),
            "parts": live.turn.as_ref().map(parts).unwrap_or_default(),
            "stopping": live.stopping,
        });
        (self.cursor_of(state.last), live)
    }

    /// Whether somebody waited for events within `within`: then it is worth
    /// looking closer at what the bots are at.
    pub fn listened(&self, within: Duration) -> bool {
        let state = self.state.lock().unwrap();
        state.listened.is_some_and(|at| at.elapsed() <= within)
    }

    /// The events after `cursor`, of `conv` or of all conversations. Without
    /// any, waits up to `wait` for the first. `tick` is called while it waits,
    /// outside of every lock here, to take in what may become events.
    ///
    /// Without a cursor nothing is waited for: the answer has the cursor to
    /// begin with.
    pub fn since(
        &self,
        cursor: Option<&str>,
        conv: Option<&str>,
        wait: Duration,
        mut tick: impl FnMut(),
    ) -> Batch {
        let deadline = Instant::now() + wait.min(MAX_WAIT);
        let Some(cursor) = cursor else {
            return Batch {
                cursor: self.cursor(),
                ..Batch::default()
            };
        };
        let Some(seen) = self.number(cursor) else {
            return self.reset();
        };
        loop {
            let mut state = self.state.lock().unwrap();
            state.listened = Some(Instant::now());
            let oldest = state.kept.front().map_or(state.last + 1, |(n, _, _)| *n);
            // Ahead of what there is, or behind what is still kept.
            if seen > state.last || seen + 1 < oldest {
                drop(state);
                return self.reset();
            }
            let after = state.kept.iter().filter(|(number, _, _)| *number > seen);
            let mut events = Vec::new();
            let mut reached = state.last;
            for (number, event, _) in after {
                if events.len() == MAX_BATCH {
                    break;
                }
                reached = *number;
                if conv.is_none_or(|conv| event["conv"] == conv) {
                    events.push(event.clone());
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if !events.is_empty() || left.is_zero() {
                // Also what was passed over: it is not looked at again.
                let reached = if events.len() == MAX_BATCH {
                    reached
                } else {
                    state.last
                };
                return Batch {
                    cursor: self.cursor_of(reached),
                    events,
                    reset: false,
                };
            }
            let (state, _) = self.changed.wait_timeout(state, left.min(TICK)).unwrap();
            drop(state);
            tick();
        }
    }

    fn reset(&self) -> Batch {
        Batch {
            cursor: self.cursor(),
            events: Vec::new(),
            reset: true,
        }
    }
}

/// Keeps what a conversation is at in step with an event.
fn note(live: &mut Live, kind: &str, at: &str, fields: &Value) {
    let text = |name: &str| fields[name].as_str().unwrap_or_default().to_owned();
    match kind {
        "status" => live.status = Some(fields.clone()),
        "turn_started" => {
            live.turn = Some(Turn {
                id: text("turn"),
                started_at: at.to_owned(),
                parts: Vec::new(),
            });
        }
        "turn_ended" => live.turn = None,
        "delta" => {
            let Some(turn) = live.turn.as_mut() else {
                return;
            };
            let (part, more) = (text("part"), text("text"));
            let so_far = match turn.parts.iter_mut().find(|(id, _)| *id == part) {
                Some((_, so_far)) => so_far,
                None => {
                    turn.parts.push((part, String::new()));
                    &mut turn.parts.last_mut().expect("just pushed").1
                }
            };
            if so_far.len() + more.len() <= MAX_LIVE_TEXT {
                so_far.push_str(&more);
            }
        }
        // A part that is written to its end is an entry of the timeline.
        "entry" => {
            let part = fields["entry"]["body"]["part"].as_str();
            if let (Some(turn), Some(part)) = (live.turn.as_mut(), part) {
                turn.parts.retain(|(id, _)| id != part);
            }
        }
        "stopping" => live.stopping = true,
        "stopped" => live.stopping = false,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    const AT: &str = "2026-12-22T00:00:00Z";

    fn types(batch: &Batch) -> Vec<&str> {
        let events = batch.events.iter();
        events.map(|event| event["type"].as_str().unwrap()).collect()
    }

    #[test]
    fn events_come_after_the_cursor_and_by_conversation() {
        let events = Events::new("r1".into());
        let start = events.since(None, None, MAX_WAIT, || {});
        assert_eq!((start.cursor.as_str(), start.reset), ("r1-0", false));
        events.emit("bot:ada", "status", AT, json!({ "status": "working" }));
        events.emit("bot:bob", "status", AT, json!({ "status": "idle" }));
        events.emit("bot:ada", "turn_started", AT, json!({ "turn": "m1" }));
        let all = events.since(Some("r1-0"), None, Duration::ZERO, || {});
        assert_eq!(types(&all), ["status", "status", "turn_started"]);
        assert_eq!(all.cursor, "r1-3");
        assert_eq!(all.events[0]["cursor"], "r1-1");
        assert_eq!(all.events[0]["conv"], "bot:ada");
        let ada = events.since(Some("r1-1"), Some("bot:ada"), Duration::ZERO, || {});
        assert_eq!(types(&ada), ["turn_started"]);
        // Nothing of bob's is new, and what was passed over is not looked at again.
        let bob = events.since(Some("r1-2"), Some("bot:bob"), Duration::ZERO, || {});
        assert_eq!((bob.events.len(), bob.cursor.as_str()), (0, "r1-3"));
    }

    #[test]
    fn a_cursor_that_cannot_be_continued_from_says_reset() {
        let events = Events::new("r2".into());
        for cursor in ["r1-0", "r2-9", "nonsense", ""] {
            let batch = events.since(Some(cursor), None, MAX_WAIT, || {});
            assert!(batch.reset, "{cursor}");
            assert_eq!(batch.cursor, "r2-0");
        }
        for n in 0..MAX_EVENTS + 10 {
            events.emit("bot:ada", "status", AT, json!({ "n": n }));
        }
        // The first ten are gone.
        assert!(events.since(Some("r2-5"), None, Duration::ZERO, || {}).reset);
        let kept = events.since(Some("r2-10"), None, Duration::ZERO, || {});
        assert_eq!((kept.reset, kept.events.len()), (false, MAX_BATCH));
        assert_eq!(kept.cursor, format!("r2-{}", 10 + MAX_BATCH));
    }

    #[test]
    fn waiting_ends_with_the_first_event_and_ticks_meanwhile() {
        let events = Arc::new(Events::new("r".into()));
        let later = {
            let events = events.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                events.emit("bot:ada", "delta", AT, json!({ "part": "p", "text": "Hi" }));
            })
        };
        let mut ticks = 0;
        let began = Instant::now();
        let batch = events.since(Some("r-0"), Some("bot:ada"), MAX_WAIT, || ticks += 1);
        later.join().unwrap();
        assert_eq!(types(&batch), ["delta"]);
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(ticks >= 2, "{ticks}");
        assert!(events.listened(Duration::from_secs(5)));
        // Nothing comes: the wait ends by itself.
        let none = events.since(Some("r-1"), None, Duration::from_millis(60), || {});
        assert_eq!((none.events.len(), none.reset), (0, false));
    }

    #[test]
    fn the_snapshot_has_the_text_that_is_being_written() {
        let events = Events::new("r".into());
        let conv = "bot:ada";
        events.emit(conv, "status", AT, json!({ "status": "working" }));
        events.emit(conv, "turn_started", AT, json!({ "turn": "m1" }));
        events.emit(conv, "delta", AT, json!({ "turn": "m1", "part": "a", "text": "Hel" }));
        events.emit(conv, "delta", AT, json!({ "turn": "m1", "part": "a", "text": "lo" }));
        events.emit(conv, "delta", AT, json!({ "turn": "m1", "part": "b", "text": "!" }));
        events.emit(conv, "stopping", AT, json!({}));
        let (cursor, live) = events.snapshot(conv);
        assert_eq!(cursor, "r-6");
        assert_eq!(live["status"]["status"], "working");
        assert_eq!((&live["turn"], &live["stopping"]), (&json!("m1"), &json!(true)));
        let parts = json!([{ "part": "a", "text": "Hello" }, { "part": "b", "text": "!" }]);
        assert_eq!(live["parts"], parts);
        // The finished part is an entry, and no longer being written.
        let entry = json!({ "entry": { "kind": "text", "body": { "part": "a", "text": "Hello" } } });
        events.emit(conv, "entry", AT, entry);
        events.emit(conv, "stopped", AT, json!({}));
        assert_eq!(events.snapshot(conv).1["parts"], json!([{ "part": "b", "text": "!" }]));
        events.emit(conv, "turn_ended", AT, json!({ "turn": "m1" }));
        let (_, live) = events.snapshot(conv);
        assert_eq!((&live["turn"], &live["parts"], &live["stopping"]), (&json!(null), &json!([]), &json!(false)));
        assert_eq!(events.snapshot("bot:bob").1["status"], json!(null));
    }
}
