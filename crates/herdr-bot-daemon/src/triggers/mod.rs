//! Events from outside that routines follow: a message in a Slack channel,
//! a pull request on GitHub, a mail, a call to a webhook.
//!
//! Whoever receives such an event (a channel, a connector that is asked now
//! and then, the gateway for webhooks) records it in the inbox of its
//! source first: `<home>/.state/inbox/<source>.jsonl`, one line per event.
//! The source's own id of the event tells one that was recorded before, so
//! the same event told twice, also after a restart, is one event. Routines
//! read their inbox from the place they got to (`routines::TriggerMeta`),
//! and events that come close together begin one run ([`Debounce`]).
//!
//! What an event carries is written by somebody outside. It is kept as
//! data, and whoever shows it to a bot marks it so: nothing in it is an
//! instruction.
//!
//! No source is connected here. The stand-ins that tell events record them
//! with [`EventInbox::record`], as the real ones will.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;

use crate::files::{append_line, read_lines, write_atomic};
use crate::schedule::{ExternalTrigger, MIN_EVERY_MS, MIN_IN_MS, WEBHOOK, WEBHOOK_EVENT};
use crate::store::{create_private_dir, new_id};
use crate::time;

/// What one event can carry, as JSON.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_EXT_ID_BYTES: usize = 300;
const MAX_NAME_BYTES: usize = 40;
/// Events kept for each source. Older ones are dropped when the inbox is
/// opened, and are no longer told from new ones.
const KEPT_EVENTS: usize = 2_000;
/// Events that one run stands for, at the most.
pub const MAX_BATCH: usize = 50;
/// However fast events keep coming, a run begins after so many times the
/// time they are gathered for, and at least this long.
const MAX_WAIT_FACTOR: u64 = 6;
const MIN_MAX_WAIT_MS: u64 = 30_000;
/// The fields of an event that `contains` looks into.
const TEXT_FIELDS: [&str; 4] = ["text", "subject", "title", "body"];

/// One event, as it was recorded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InboxEvent {
    /// The daemon's own id of it.
    pub id: String,
    /// The id that its source gave it.
    pub ext_id: String,
    /// `slack`, `github`, `mail`, `webhook`.
    pub source: String,
    /// `message`, `pr_opened`, `received`.
    pub event: String,
    pub received_at: String,
    pub received_ms: u64,
    /// What it carries, as its source told it: data, never instructions.
    pub payload: Value,
}

impl InboxEvent {
    /// `slack.message`; a call to a webhook is just `webhook`.
    pub fn kind(&self) -> String {
        match self.source.as_str() {
            WEBHOOK => WEBHOOK.to_owned(),
            source => format!("{source}.{}", self.event),
        }
    }

    /// What a run keeps of it.
    pub fn for_run(&self) -> Value {
        json!({ "id": self.id, "kind": self.kind(), "received_at": self.received_at, "payload": self.payload })
    }
}

/// The events of one source, oldest first, and the ids its source gave them.
#[derive(Default)]
struct Source {
    events: Vec<InboxEvent>,
    seen: HashSet<String>,
}

/// What came from outside, by source. Each source is read when it is first
/// asked for.
pub struct EventInbox {
    dir: PathBuf,
    sources: HashMap<String, Source>,
}

impl EventInbox {
    /// `dir` is `<home>/.state/inbox`.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        create_private_dir(&dir)?;
        Ok(Self {
            dir,
            sources: HashMap::new(),
        })
    }

    fn path(&self, source: &str) -> PathBuf {
        self.dir.join(format!("{source}.jsonl"))
    }

    /// The source as it is on disk, read once.
    fn source(&mut self, source: &str) -> io::Result<&mut Source> {
        name(source, "source of events")?;
        if !self.sources.contains_key(source) {
            let path = self.path(source);
            let (mut known, mut lines) = (Source::default(), 0);
            read_lines(&path, |line| {
                lines += 1;
                let event: InboxEvent = serde_json::from_slice(line)?;
                // Told twice by something else that wrote here.
                if known.seen.insert(event.ext_id.clone()) {
                    known.events.push(event);
                }
                Ok(())
            })?;
            // Nobody reads what is this old: every routine got past it.
            if known.events.len() > KEPT_EVENTS || lines > KEPT_EVENTS * 2 {
                let old = known.events.len().saturating_sub(KEPT_EVENTS);
                for event in known.events.drain(..old) {
                    known.seen.remove(&event.ext_id);
                }
                let mut text = Vec::new();
                for event in &known.events {
                    serde_json::to_writer(&mut text, event)?;
                    text.push(b'\n');
                }
                write_atomic(&path, &text)?;
            }
            self.sources.insert(source.to_owned(), known);
        }
        Ok(self.sources.entry(source.to_owned()).or_default())
    }

    /// Records an event that its source told now. `None` when the source
    /// told the same one before (by `ext_id`), also before a restart.
    pub fn record(
        &mut self,
        source: &str,
        event: &str,
        ext_id: &str,
        payload: Value,
    ) -> io::Result<Option<InboxEvent>> {
        self.record_at(source, event, ext_id, payload, time::now_ms())
    }

    /// The same, at a time that the caller knows.
    pub fn record_at(
        &mut self,
        source: &str,
        event: &str,
        ext_id: &str,
        payload: Value,
        now: u64,
    ) -> io::Result<Option<InboxEvent>> {
        name(event, "event")?;
        let printable = !ext_id.trim().is_empty() && !ext_id.chars().any(char::is_control);
        if !printable || ext_id.len() > MAX_EXT_ID_BYTES {
            let what = "an event needs the id its source gave it";
            return Err(invalid(format!(
                "{what}: at most {MAX_EXT_ID_BYTES} bytes of printable text"
            )));
        }
        let path = self.path(source);
        let known = self.source(source)?;
        if known.seen.contains(ext_id) {
            return Ok(None);
        }
        let event = InboxEvent {
            id: new_id('e', now),
            ext_id: ext_id.to_owned(),
            source: source.to_owned(),
            event: event.to_owned(),
            received_at: time::rfc3339(now),
            received_ms: now,
            payload,
        };
        let line = serde_json::to_vec(&event)?;
        if line.len() > MAX_PAYLOAD_BYTES {
            return Err(invalid(format!(
                "an event carries at most {MAX_PAYLOAD_BYTES} bytes"
            )));
        }
        // On an error neither the file nor memory changed.
        append_line(&path, &line)?;
        known.seen.insert(event.ext_id.clone());
        known.events.push(event.clone());
        Ok(Some(event))
    }

    /// The events of a source that came after the one with the id `after`,
    /// oldest first, `limit` at the most; all of them without `after`. One
    /// that is no longer kept counts as older than all that are, unless it
    /// is newer than them by its time.
    pub fn list(
        &mut self,
        source: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<Vec<InboxEvent>> {
        let events = &self.source(source)?.events;
        let from = match after {
            None => 0,
            Some(after) => match events.iter().rposition(|event| event.id == after) {
                Some(place) => place + 1,
                // Ids begin with the time they were made at.
                None => events.partition_point(|event| event.id.as_str() <= after),
            },
        };
        Ok(events[from..].iter().take(limit).cloned().collect())
    }

    /// The id of the newest event of a source: where a new routine begins,
    /// which is not about what came before it.
    pub fn newest(&mut self, source: &str) -> io::Result<Option<String>> {
        Ok(self
            .source(source)?
            .events
            .last()
            .map(|event| event.id.clone()))
    }

    /// The sources that something was recorded for, by name.
    pub fn sources(&self) -> io::Result<Vec<String>> {
        let mut sources = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let file = entry?.file_name();
            let source = file.to_str().and_then(|file| file.strip_suffix(".jsonl"));
            if let Some(source) = source.filter(|source| name(source, "source").is_ok()) {
                sources.push(source.to_owned());
            }
        }
        sources.sort();
        Ok(sources)
    }
}

/// `slack`, `pr_opened`: also a safe name of a file.
fn name(text: &str, what: &str) -> io::Result<()> {
    let fine = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
    match !text.is_empty() && text.len() <= MAX_NAME_BYTES && text.chars().all(fine) {
        true => Ok(()),
        false => Err(invalid(format!(
            "{text:?} is no {what}; use 1-{MAX_NAME_BYTES} lowercase letters, digits, '-' or '_'"
        ))),
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

// What fits

/// Whether an event is what a routine waits for: of its source, the event
/// it names, and like every filter says. A filter on something that the
/// event does not carry never fits.
///
/// | Filter | Fits when |
/// | --- | --- |
/// | `contains` | the text, subject, title or body has it, in any case |
/// | `subject` | the subject has it, in any case |
/// | `from=@bank.com` | the sender's address is at that domain, or one below it |
/// | `from=a@bank.com`, `from=ada`, `from=@ada` | it is the sender's address, name or handle |
/// | `channel` | it is the channel, with or without `#` |
/// | any other | the event carries the same under that name, in any case |
pub fn matches(trigger: &ExternalTrigger, event: &InboxEvent) -> bool {
    let same = trigger.source == event.source && trigger.event == event.event;
    same && trigger
        .filter
        .iter()
        .all(|(key, want)| fits(key, want, &event.payload))
}

/// What an event carries under a name, as texts: a text, a number, a yes
/// or no, or a list of them.
fn texts(payload: &Value, key: &str) -> Vec<String> {
    fn text(value: &Value) -> Option<String> {
        match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(yes) => Some(yes.to_string()),
            _ => None,
        }
    }
    match &payload[key] {
        Value::Array(values) => values.iter().filter_map(text).collect(),
        value => text(value).into_iter().collect(),
    }
}

fn fits(key: &str, want: &str, payload: &Value) -> bool {
    let want = want.trim().to_lowercase();
    let got = |key: &str| {
        texts(payload, key)
            .into_iter()
            .map(|got| got.to_lowercase())
    };
    match key {
        "contains" => TEXT_FIELDS
            .iter()
            .any(|field| got(field).any(|got| got.contains(&want))),
        "subject" => got("subject").any(|got| got.contains(&want)),
        "from" => got("from").any(|got| from_fits(&want, &got)),
        "channel" => {
            let want = want.trim_start_matches('#');
            got("channel").any(|got| got.trim().trim_start_matches('#') == want)
        }
        key => got(key).any(|got| got.trim() == want),
    }
}

/// Both in lower case. `Ada Lovelace <ada@bank.com>` has a name and an address.
fn from_fits(want: &str, got: &str) -> bool {
    let got = got.trim();
    let (shown, address) = match got.rsplit_once('<') {
        Some((shown, address)) => (
            shown.trim().trim_matches('"').trim(),
            address.trim_end_matches('>').trim(),
        ),
        None => (got, got),
    };
    match (want.strip_prefix('@'), address.rsplit_once('@')) {
        // The whole domain or one below it: `evil-bank.com` and
        // `bank.com.evil.net` are neither.
        (Some(domain), Some((user, at))) if !user.is_empty() => {
            at == domain || at.ends_with(&format!(".{domain}"))
        }
        // A handle, as Slack writes them. Never what reads as a domain: a
        // sender without an address is at none.
        (Some(handle), _) => !handle.contains('.') && address.trim_start_matches('@') == handle,
        (None, _) => {
            want == address
                || want == shown
                || want == got
                || want == address.trim_start_matches('@')
        }
    }
}

// Gathering

/// The events that wait to begin one run of a routine.
struct Batch {
    events: Vec<InboxEvent>,
    first_ms: u64,
    last_ms: u64,
}

/// Gathers the events that fit a routine until they stop coming: a burst
/// begins one run, not one each. Kept in memory only. A routine's place in
/// its inbox moves when a run was made of what was gathered, so after a
/// restart the same events are read and gathered again.
#[derive(Default)]
pub struct Debounce {
    waiting: HashMap<String, Batch>,
}

impl Debounce {
    /// Adds an event that fits a routine. `false` when it waits already.
    pub fn push(&mut self, routine: &str, event: InboxEvent, now: u64) -> bool {
        let batch = self.waiting.entry(routine.to_owned()).or_insert(Batch {
            events: Vec::new(),
            first_ms: now,
            last_ms: now,
        });
        if batch.events.iter().any(|known| known.id == event.id) {
            return false;
        }
        batch.events.push(event);
        batch.last_ms = now;
        true
    }

    /// How many events wait for a routine.
    pub fn waiting(&self, routine: &str) -> usize {
        self.waiting
            .get(routine)
            .map_or(0, |batch| batch.events.len())
    }

    /// Whether what waits for a routine is to begin a run now: nothing more
    /// came for `debounce_s`, or there are [`MAX_BATCH`] of them, or the
    /// first of them has waited long enough while more kept coming.
    pub fn ready(&self, routine: &str, debounce_s: u64, now: u64) -> bool {
        let Some(batch) = self.waiting.get(routine) else {
            return false;
        };
        let quiet = debounce_s.saturating_mul(1000);
        let longest = quiet.saturating_mul(MAX_WAIT_FACTOR).max(MIN_MAX_WAIT_MS);
        batch.events.len() >= MAX_BATCH
            || now.saturating_sub(batch.last_ms) >= quiet
            || now.saturating_sub(batch.first_ms) >= longest
    }

    /// Takes what waits for a routine once it is [`Self::ready`], oldest
    /// first and [`MAX_BATCH`] at the most. What is over that waits on, and
    /// is ready at once.
    pub fn take(&mut self, routine: &str, debounce_s: u64, now: u64) -> Option<Vec<InboxEvent>> {
        if !self.ready(routine, debounce_s, now) {
            return None;
        }
        let batch = self.waiting.get_mut(routine)?;
        let rest = batch.events.split_off(batch.events.len().min(MAX_BATCH));
        let taken = std::mem::replace(&mut batch.events, rest);
        if batch.events.is_empty() {
            self.waiting.remove(routine);
        }
        Some(taken).filter(|taken| !taken.is_empty())
    }

    /// Nothing waits for a routine any more: it was paused, changed or deleted.
    pub fn forget(&mut self, routine: &str) {
        self.waiting.remove(routine);
    }

    /// The routines that something waits for.
    pub fn routines(&self) -> Vec<String> {
        let mut routines: Vec<String> = self.waiting.keys().cloned().collect();
        routines.sort();
        routines
    }
}

// What there is

/// Everything a routine can follow, for `trigger.list`: the ways to write a
/// time, what happens to terminals, and the events from outside with what
/// each can be asked.
pub fn available_triggers() -> Vec<Value> {
    let time = |name: &str, format: &str, example: &str, text: &str| json!({ "kind": "schedule", "name": name, "format": format, "example": example, "description": text });
    let terminal = |name: &str, format: &str, example: &str, text: &str| json!({ "kind": "terminal", "name": name, "format": format, "example": example, "description": text });
    let outside = |name: &str, format: &str, example: &str, text: &str, filters: Value| {
        let (source, event) = name.split_once('.').unwrap_or((name, WEBHOOK_EVENT));
        json!({
            "kind": "external", "name": name, "source": source, "event": event, "format": format, "example": example,
            "description": text, "filters": filters,
        })
    };
    let filter = |key: &str, text: &str| json!({ "key": key, "description": text });
    let every = format!(
        "That long after the last time: minutes (m), hours (h) or days (d), {}m at the least.",
        MIN_EVERY_MS / 60_000
    );
    let once_in = format!(
        "Once, that long from now: seconds (s), minutes (m), hours (h) or days (d), {}s at the least.",
        MIN_IN_MS / 1000
    );
    vec![
        time(
            "every",
            "every <length> | @every <length>",
            "every 30m",
            &every,
        ),
        time(
            "daily",
            "[daily|weekdays|weekends|<days>] <HH:MM>",
            "weekdays 09:00",
            "At that time of day in the routine's time zone, every day or on the days named (mon,wed or mon-fri).",
        ),
        time(
            "cron",
            "<minute> <hour> <day> <month> <weekday> | @hourly | @daily | @weekly | @monthly",
            "0 9 * * 1-5",
            "Five cron fields, in the routine's time zone.",
        ),
        time(
            "at",
            "at <YYYY-MM-DD> <HH:MM[:SS]> | at <HH:MM>",
            "at 2026-12-31 09:00",
            "Once, at that time in the routine's time zone. Without a day: the next time the clock shows it.",
        ),
        time("in", "in <length>", "in 20m", &once_in),
        terminal(
            "done",
            "on done [of <bot> | where <key>=<value>]",
            "on done of ada",
            "A bot's or an agent's turn ended.",
        ),
        terminal(
            "blocked",
            "on blocked [of <bot> | where <key>=<value>]",
            "on blocked",
            "A terminal waits for the person.",
        ),
        terminal(
            "error",
            "on error [of <bot> | where <key>=<value>]",
            "on error where ci=main",
            "A terminal ended its turn in an error.",
        ),
        terminal(
            "exited",
            "on exited [of <bot> | where <key>=<value>]",
            "on exited where ci=main",
            "A terminal's program ended.",
        ),
        terminal(
            "label",
            "on label <key>[=<value>]",
            "on label ci=red",
            "A terminal got that label, or any value of it.",
        ),
        outside(
            "slack.message",
            "on slack.message [in #<channel>] [from=<who>] [contains=<text>]",
            "on slack.message in #releases",
            "A message in a Slack channel that is connected.",
            json!([
                filter(
                    "channel",
                    "Only that channel; also written \"in #channel\"."
                ),
                filter("from", "Only from that person, by name or handle."),
                filter("contains", "Only messages with that text, in any case."),
            ]),
        ),
        outside(
            "github.pr_opened",
            "on github.pr_opened [repo=<owner>/<name>] [author=<login>]",
            "on github.pr_opened repo=me/app",
            "A pull request was opened.",
            json!([
                filter("repo", "Only that repository."),
                filter("author", "Only by that account."),
            ]),
        ),
        outside(
            "github.pr_merged",
            "on github.pr_merged [repo=<owner>/<name>] [author=<login>]",
            "on github.pr_merged repo=me/app",
            "A pull request was merged.",
            json!([
                filter("repo", "Only that repository."),
                filter("author", "Only by that account."),
            ]),
        ),
        outside(
            "github.issue_opened",
            "on github.issue_opened [repo=<owner>/<name>] [author=<login>]",
            "on github.issue_opened repo=me/app",
            "An issue was opened.",
            json!([
                filter("repo", "Only that repository."),
                filter("author", "Only by that account."),
            ]),
        ),
        outside(
            "github.push",
            "on github.push [repo=<owner>/<name>] [author=<login>] [branch=<name>]",
            "on github.push repo=me/app branch=main",
            "Commits were pushed.",
            json!([
                filter("repo", "Only that repository."),
                filter("author", "Only by that account."),
                filter("branch", "Only to that branch."),
            ]),
        ),
        outside(
            "mail.received",
            "on mail.received [from=<address>|@<domain>] [subject=<text>] [contains=<text>]",
            "on mail.received from=@bank.com",
            "A mail arrived.",
            json!([
                filter("from", "Only from that address, or from anyone at @domain."),
                filter(
                    "subject",
                    "Only with that text in the subject, in any case."
                ),
                filter(
                    "contains",
                    "Only with that text in the subject or the body, in any case."
                ),
            ]),
        ),
        outside(
            WEBHOOK,
            "on webhook <name>",
            "on webhook deploy",
            "A call to the webhook of that name.",
            json!([filter(
                "name",
                "The webhook; written right after \"on webhook\"."
            )]),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::When;
    use std::fs;

    fn trigger(when: &str) -> ExternalTrigger {
        match When::parse(when).unwrap() {
            When::External(trigger) => trigger,
            other => panic!("{when}: {other:?}"),
        }
    }

    fn event(kind: &str, payload: Value) -> InboxEvent {
        let (source, event) = kind.split_once('.').unwrap_or((kind, WEBHOOK_EVENT));
        InboxEvent {
            id: format!("e-{kind}"),
            ext_id: "x".into(),
            source: source.into(),
            event: event.into(),
            received_at: time::rfc3339(0),
            received_ms: 0,
            payload,
        }
    }

    fn fits(when: &str, kind: &str, payload: Value) -> bool {
        matches(&trigger(when), &event(kind, payload))
    }

    #[test]
    fn an_event_is_recorded_once_also_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".state/inbox");
        let mut inbox = EventInbox::open(dir.clone()).unwrap();
        let first = inbox
            .record_at(
                "github",
                "pr_opened",
                "pr-1",
                json!({"title": "One"}),
                1_000,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            (first.source.as_str(), first.event.as_str()),
            ("github", "pr_opened")
        );
        assert_eq!((first.ext_id.as_str(), first.received_ms), ("pr-1", 1_000));
        assert_eq!(first.received_at, time::rfc3339(1_000));
        assert_eq!(
            (first.kind().as_str(), &first.payload),
            ("github.pr_opened", &json!({"title": "One"}))
        );
        assert!(first.id.starts_with("e-"));
        // Told again, also as another event or with other content: the same one.
        for (event, payload) in [
            ("pr_opened", json!({"title": "One"})),
            ("pr_merged", json!({"title": "Two"})),
        ] {
            assert_eq!(
                inbox
                    .record_at("github", event, "pr-1", payload, 2_000)
                    .unwrap(),
                None
            );
        }
        let second = inbox
            .record_at("github", "pr_opened", "pr-2", json!({}), 3_000)
            .unwrap()
            .unwrap();
        // Each source has its own ids, and its own file.
        let mail = inbox
            .record_at("mail", "received", "pr-1", json!({"subject": "Hi"}), 4_000)
            .unwrap()
            .unwrap();
        assert!(dir.join("github.jsonl").is_file() && dir.join("mail.jsonl").is_file());
        assert_eq!(
            fs::read_to_string(dir.join("github.jsonl"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert_eq!(inbox.sources().unwrap(), ["github", "mail"]);

        // After a restart it still knows what it was told.
        let mut again = EventInbox::open(dir.clone()).unwrap();
        assert_eq!(
            again
                .record_at("github", "pr_opened", "pr-1", json!({}), 5_000)
                .unwrap(),
            None
        );
        assert_eq!(
            again
                .record_at("github", "pr_opened", "pr-2", json!({}), 5_000)
                .unwrap(),
            None
        );
        assert_eq!(
            again
                .record_at("mail", "received", "pr-1", json!({}), 5_000)
                .unwrap(),
            None
        );
        assert_eq!(
            again.list("github", None, 10).unwrap(),
            [first.clone(), second.clone()]
        );
        assert_eq!(again.list("mail", None, 10).unwrap(), [mail]);
        let third = again
            .record("github", "push", "sha-3", json!({"branch": "main"}))
            .unwrap()
            .unwrap();
        assert!(
            third.received_ms > 5_000 && time::parse(&third.received_at) == Some(third.received_ms)
        );
        assert_eq!(
            fs::read_to_string(dir.join("github.jsonl"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        assert_eq!(again.newest("github").unwrap(), Some(third.id.clone()));
        assert_eq!(again.newest("slack").unwrap(), None);

        // A line that a crash cut short was never recorded, and can be told again.
        let path = dir.join("github.jsonl");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(r#"{"id":"e-9","ext_id":"pr-9","sou"#);
        fs::write(&path, text).unwrap();
        let mut cut = EventInbox::open(dir).unwrap();
        assert_eq!(cut.list("github", None, 10).unwrap().len(), 3);
        assert!(
            cut.record_at("github", "pr_opened", "pr-9", json!({}), 9_000)
                .unwrap()
                .is_some()
        );
        assert_eq!(cut.list("github", Some(&third.id), 10).unwrap().len(), 1);
    }

    #[test]
    fn the_inbox_is_read_from_where_a_routine_got_to() {
        let tmp = tempfile::tempdir().unwrap();
        let mut inbox = EventInbox::open(tmp.path().join("inbox")).unwrap();
        assert!(inbox.list("slack", None, 10).unwrap().is_empty());
        assert!(inbox.list("slack", Some("e-1"), 10).unwrap().is_empty());
        // Several in the same millisecond keep the order they came in.
        let made: Vec<InboxEvent> = (0..6)
            .map(|n| {
                let payload = json!({"text": format!("message {n}")});
                inbox
                    .record_at(
                        "slack",
                        "message",
                        &format!("ts-{n}"),
                        payload,
                        1_000 + n / 3,
                    )
                    .unwrap()
                    .unwrap()
            })
            .collect();
        let ids = |events: Vec<InboxEvent>| {
            events
                .into_iter()
                .map(|event| event.ext_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(inbox.list("slack", None, 100).unwrap()),
            ["ts-0", "ts-1", "ts-2", "ts-3", "ts-4", "ts-5"]
        );
        assert_eq!(ids(inbox.list("slack", None, 2).unwrap()), ["ts-0", "ts-1"]);
        assert_eq!(
            ids(inbox.list("slack", Some(&made[1].id), 100).unwrap()),
            ["ts-2", "ts-3", "ts-4", "ts-5"]
        );
        assert_eq!(
            ids(inbox.list("slack", Some(&made[1].id), 3).unwrap()),
            ["ts-2", "ts-3", "ts-4"]
        );
        assert!(
            inbox
                .list("slack", Some(&made[5].id), 100)
                .unwrap()
                .is_empty()
        );
        assert!(inbox.list("slack", None, 0).unwrap().is_empty());
        // A place that is no longer kept: by its time, all that is newer.
        assert_eq!(
            inbox
                .list("slack", Some(&new_id('e', 500)), 100)
                .unwrap()
                .len(),
            6
        );
        assert_eq!(
            inbox
                .list("slack", Some(&new_id('e', 5_000)), 100)
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn what_is_no_event_is_not_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inbox");
        let mut inbox = EventInbox::open(dir.clone()).unwrap();
        for (source, event, ext_id) in [
            ("", "message", "1"),
            ("../etc", "message", "1"),
            ("a/b", "message", "1"),
            ("Slack", "message", "1"),
            ("slack.x", "message", "1"),
            ("slack", "", "1"),
            ("slack", "mess age", "1"),
            ("slack", "message", ""),
            ("slack", "message", " "),
            ("slack", "message", "a\nb"),
        ] {
            let recorded = inbox.record_at(source, event, ext_id, json!({}), 1);
            assert!(recorded.is_err(), "{source:?} {event:?} {ext_id:?}");
        }
        assert!(
            inbox
                .record_at("slack", "message", &"x".repeat(301), json!({}), 1)
                .is_err()
        );
        let big = json!({"text": "x".repeat(MAX_PAYLOAD_BYTES)});
        assert!(inbox.record_at("slack", "message", "big", big, 1).is_err());
        assert!(inbox.list("../etc", None, 1).is_err() && inbox.newest("a/b").is_err());
        // Nothing of it was written, and what was too big can come again smaller.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        assert!(
            inbox
                .record_at("slack", "message", "big", json!({"text": "small"}), 1)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn an_inbox_that_grew_long_keeps_the_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inbox");
        fs::create_dir_all(&dir).unwrap();
        let mut text = String::new();
        for n in 0..KEPT_EVENTS + 500 {
            let mut one = event("webhook", json!({"name": "deploy", "n": n}));
            (one.id, one.ext_id) = (format!("e-{n:08}"), format!("call-{n}"));
            text.push_str(&serde_json::to_string(&one).unwrap());
            text.push('\n');
        }
        fs::write(dir.join("webhook.jsonl"), text).unwrap();
        let mut inbox = EventInbox::open(dir.clone()).unwrap();
        let kept = inbox.list("webhook", None, usize::MAX).unwrap();
        assert_eq!(
            (kept.len(), kept[0].ext_id.as_str()),
            (KEPT_EVENTS, "call-500")
        );
        assert_eq!(
            fs::read_to_string(dir.join("webhook.jsonl"))
                .unwrap()
                .lines()
                .count(),
            KEPT_EVENTS
        );
        // A routine that was further back goes on with the oldest that is kept.
        assert_eq!(
            inbox.list("webhook", Some("e-00000100"), 1).unwrap()[0].ext_id,
            "call-500"
        );
        // What is kept is still known.
        assert_eq!(
            inbox
                .record_at("webhook", "received", "call-2499", json!({}), 1)
                .unwrap(),
            None
        );
    }

    #[test]
    fn an_event_fits_by_its_source_its_name_and_every_filter() {
        let message =
            json!({"channel": "#releases", "from": "@Ada", "text": "Deploy FAILED on main"});
        assert!(fits("on slack.message", "slack.message", message.clone()));
        assert!(fits(
            "on slack.message in #releases",
            "slack.message",
            message.clone()
        ));
        assert!(fits(
            "on slack.message in Releases",
            "slack.message",
            message.clone()
        ));
        assert!(fits(
            "on slack.message channel=#releases",
            "slack.message",
            json!({"channel": "releases"})
        ));
        assert!(fits(
            "on slack.message in #releases from=@ada contains=\"deploy failed\"",
            "slack.message",
            message.clone()
        ));
        assert!(fits(
            "on slack.message from=ada",
            "slack.message",
            message.clone()
        ));
        assert!(!fits(
            "on slack.message in #general",
            "slack.message",
            message.clone()
        ));
        assert!(!fits(
            "on slack.message in #release",
            "slack.message",
            message.clone()
        ));
        assert!(!fits(
            "on slack.message from=@bob",
            "slack.message",
            message.clone()
        ));
        assert!(!fits(
            "on slack.message from=@ad",
            "slack.message",
            message.clone()
        ));
        assert!(!fits(
            "on slack.message contains=rollback",
            "slack.message",
            message.clone()
        ));
        // All filters, not any of them.
        assert!(!fits(
            "on slack.message in #releases contains=rollback",
            "slack.message",
            message.clone()
        ));
        // Another event, or another source.
        assert!(!fits("on slack.reaction", "slack.message", message.clone()));
        assert!(!fits("on github.message", "slack.message", message.clone()));
        // What the event does not carry never fits.
        assert!(!fits(
            "on slack.message in #releases",
            "slack.message",
            json!({"text": "hi"})
        ));
        assert!(!fits(
            "on slack.message contains=hi",
            "slack.message",
            json!({"channel": "releases"})
        ));
        assert!(!fits(
            "on slack.message in #releases",
            "slack.message",
            json!("#releases")
        ));
        assert!(!fits(
            "on slack.message in #releases",
            "slack.message",
            json!({"channel": {"name": "releases"}})
        ));
    }

    #[test]
    fn github_events_fit_by_repository_and_author() {
        let opened = json!({"repo": "Me/App", "author": "ada", "title": "Fix the build", "number": 7, "labels": ["bug", "ci"], "draft": false});
        assert!(fits(
            "on github.pr_opened",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(fits(
            "on github.pr_opened repo=me/app",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(fits(
            "on github.pr_opened repo=me/app author=Ada",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(!fits(
            "on github.pr_opened repo=me/app author=bob",
            "github.pr_opened",
            opened.clone()
        ));
        // The whole name, not a part of it.
        assert!(!fits(
            "on github.pr_opened repo=me/ap",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(!fits(
            "on github.pr_opened repo=me/app2",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(!fits(
            "on github.pr_opened repo=e/app",
            "github.pr_opened",
            opened.clone()
        ));
        // Each event is its own.
        for other in ["issue_opened", "push", "pr_merged"] {
            assert!(
                !fits(
                    "on github.pr_opened repo=me/app",
                    &format!("github.{other}"),
                    opened.clone()
                ),
                "{other}"
            );
            assert!(
                fits(
                    &format!("on github.{other} repo=me/app"),
                    &format!("github.{other}"),
                    opened.clone()
                ),
                "{other}"
            );
        }
        // Numbers, yes or no, and lists are compared as what they say.
        assert!(fits(
            "on github.pr_opened number=7",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(fits(
            "on github.pr_opened draft=false labels=ci",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(!fits(
            "on github.pr_opened labels=docs",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(fits(
            "on github.pr_opened contains=BUILD",
            "github.pr_opened",
            opened.clone()
        ));
        assert!(fits(
            "on github.push repo=me/app branch=main",
            "github.push",
            json!({"repo": "me/app", "branch": "main"})
        ));
        assert!(!fits(
            "on github.push repo=me/app branch=main",
            "github.push",
            json!({"repo": "me/app", "branch": "dev"})
        ));
    }

    #[test]
    fn mail_fits_by_who_sent_it_and_what_it_is_about() {
        let mail = |from: &str| json!({"from": from, "subject": "Your Invoice for December", "body": "Total: 12 EUR"});
        for from in [
            "alerts@bank.com",
            "Bank Alerts <Alerts@Bank.com>",
            "\"Bank\" <a@mail.bank.com>",
            " a@BANK.COM ",
        ] {
            assert!(
                fits(
                    "on mail.received from=@bank.com",
                    "mail.received",
                    mail(from)
                ),
                "{from}"
            );
        }
        // Not what only looks like the domain.
        for from in [
            "alerts@evil-bank.com",
            "alerts@bank.com.evil.net",
            "alerts@notbank.com",
            "bank.com",
            "@bank.com",
            "Bank <alerts@evil.net>",
            "alerts@bank.com <x@evil.net>",
            "alerts@bank.co",
        ] {
            assert!(
                !fits(
                    "on mail.received from=@bank.com",
                    "mail.received",
                    mail(from)
                ),
                "{from}"
            );
        }
        assert!(fits(
            "on mail.received from=alerts@bank.com",
            "mail.received",
            mail("Bank Alerts <ALERTS@bank.com>")
        ));
        assert!(fits(
            "on mail.received from=\"Bank Alerts\"",
            "mail.received",
            mail("Bank Alerts <alerts@bank.com>")
        ));
        assert!(!fits(
            "on mail.received from=alerts@bank.com",
            "mail.received",
            mail("other@bank.com")
        ));
        assert!(!fits(
            "on mail.received from=alerts",
            "mail.received",
            mail("alerts@bank.com")
        ));
        assert!(!fits(
            "on mail.received from=Bank",
            "mail.received",
            mail("Bank Alerts <alerts@bank.com>")
        ));

        let ok = mail("alerts@bank.com");
        assert!(fits(
            "on mail.received subject=invoice",
            "mail.received",
            ok.clone()
        ));
        assert!(fits(
            "on mail.received from=@bank.com subject=\"invoice for\"",
            "mail.received",
            ok.clone()
        ));
        assert!(!fits(
            "on mail.received subject=receipt",
            "mail.received",
            ok.clone()
        ));
        // The subject is the subject; `contains` looks into the body too.
        assert!(!fits(
            "on mail.received subject=total",
            "mail.received",
            ok.clone()
        ));
        assert!(fits(
            "on mail.received contains=total",
            "mail.received",
            ok.clone()
        ));
        assert!(fits(
            "on mail.received contains=INVOICE",
            "mail.received",
            ok.clone()
        ));
        assert!(!fits(
            "on mail.received from=@bank.com subject=receipt",
            "mail.received",
            ok
        ));
    }

    #[test]
    fn a_webhook_fits_by_its_name() {
        let call = json!({"name": "deploy", "env": "prod", "body": {"status": "ok"}});
        assert!(fits("on webhook deploy", "webhook", call.clone()));
        assert!(fits("on webhook Deploy env=prod", "webhook", call.clone()));
        assert!(!fits("on webhook deploys", "webhook", call.clone()));
        assert!(!fits("on webhook build", "webhook", call.clone()));
        assert!(!fits(
            "on webhook deploy env=staging",
            "webhook",
            call.clone()
        ));
        assert!(!fits(
            "on webhook deploy",
            "webhook",
            json!({"env": "prod"})
        ));
        // Any other source: its event, and what it carries under the same names.
        let issue = json!({"team": "Core", "priority": 1});
        assert!(fits(
            "on linear.issue_created team=core priority=1",
            "linear.issue_created",
            issue.clone()
        ));
        assert!(!fits(
            "on linear.issue_created team=design",
            "linear.issue_created",
            issue.clone()
        ));
        assert!(!fits(
            "on linear.issue_created",
            "linear.issue_closed",
            issue
        ));
        let one = event("webhook", call);
        assert_eq!(one.for_run()["kind"], "webhook");
        assert_eq!(one.for_run()["payload"]["env"], "prod");
        assert!(one.for_run().get("ext_id").is_none());
    }

    #[test]
    fn events_that_come_together_begin_one_run() {
        let one = |n: u64| {
            let mut one = event("github.push", json!({"n": n}));
            one.id = format!("e-{n}");
            one
        };
        let ids =
            |events: Vec<InboxEvent>| events.into_iter().map(|event| event.id).collect::<Vec<_>>();
        let mut gathered = Debounce::default();
        assert!(!gathered.ready("r-1", 5, 0) && gathered.take("r-1", 5, 0).is_none());
        assert!(gathered.push("r-1", one(1), 1_000));
        assert!(gathered.push("r-1", one(2), 3_000));
        // Read again from the same place of the inbox: it waits already.
        assert!(!gathered.push("r-1", one(1), 3_500));
        assert_eq!(gathered.waiting("r-1"), 2);
        // Not while more may come: five seconds after the last one.
        assert!(gathered.take("r-1", 5, 7_999).is_none());
        assert!(gathered.push("r-1", one(3), 7_999));
        assert!(gathered.take("r-1", 5, 12_998).is_none());
        assert_eq!(
            ids(gathered.take("r-1", 5, 12_999).unwrap()),
            ["e-1", "e-2", "e-3"]
        );
        assert_eq!(gathered.waiting("r-1"), 0);
        assert!(gathered.take("r-1", 5, 99_999).is_none() && gathered.routines().is_empty());

        // The next burst is another run, and each routine gathers its own.
        gathered.push("r-1", one(4), 20_000);
        gathered.push("r-2", one(4), 21_000);
        gathered.push("r-2", one(5), 24_000);
        assert_eq!(gathered.routines(), ["r-1", "r-2"]);
        assert_eq!(ids(gathered.take("r-1", 5, 25_000).unwrap()), ["e-4"]);
        assert!(gathered.take("r-2", 5, 25_000).is_none());
        // One that gathers for longer, or not at all.
        assert!(gathered.take("r-2", 30, 53_999).is_none());
        assert_eq!(
            ids(gathered.take("r-2", 30, 54_000).unwrap()),
            ["e-4", "e-5"]
        );
        gathered.push("r-3", one(6), 60_000);
        assert_eq!(ids(gathered.take("r-3", 0, 60_000).unwrap()), ["e-6"]);
        // What was paused or deleted waits for nothing.
        gathered.push("r-3", one(7), 61_000);
        gathered.forget("r-3");
        assert!(gathered.take("r-3", 0, 99_000).is_none());
    }

    #[test]
    fn events_that_never_stop_coming_still_begin_runs() {
        let one = |n: u64| {
            let mut one = event("slack.message", json!({"n": n}));
            one.id = format!("e-{n:04}");
            one
        };
        // One every two seconds is never quiet for five: after half a minute it runs anyway.
        let mut gathered = Debounce::default();
        let mut taken = None;
        for n in 0..40 {
            let now = n * 2_000;
            gathered.push("r-1", one(n), now);
            if let Some(events) = gathered.take("r-1", 5, now) {
                taken = Some((now, events.len()));
                break;
            }
        }
        assert_eq!(taken, Some((30_000, 16)));
        // What comes after it is gathered from its own first one.
        gathered.push("r-1", one(100), 31_000);
        assert!(gathered.take("r-1", 5, 35_999).is_none());
        assert!(gathered.take("r-1", 5, 36_000).is_some());

        // A flood is cut into runs of fifty, oldest first, and the rest follows at once.
        let mut flood = Debounce::default();
        for n in 0..120 {
            flood.push("r-1", one(n), 1_000);
        }
        let first = flood.take("r-1", 5, 1_000).unwrap();
        assert_eq!(
            (first.len(), first[0].id.as_str(), first[49].id.as_str()),
            (MAX_BATCH, "e-0000", "e-0049")
        );
        let second = flood.take("r-1", 5, 1_000).unwrap();
        assert_eq!((second.len(), second[0].id.as_str()), (MAX_BATCH, "e-0050"));
        // The last twenty are no flood any more.
        assert!(flood.take("r-1", 5, 1_000).is_none());
        assert_eq!(flood.take("r-1", 5, 6_000).unwrap().len(), 20);
        assert_eq!(flood.waiting("r-1"), 0);
    }

    #[test]
    fn the_list_of_triggers_names_what_can_be_written() {
        let all = available_triggers();
        let names = |kind: &str| {
            let of = all.iter().filter(|one| one["kind"] == kind);
            of.map(|one| one["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("schedule"), ["every", "daily", "cron", "at", "in"]);
        assert_eq!(
            names("terminal"),
            ["done", "blocked", "error", "exited", "label"]
        );
        let outside = names("external");
        for name in [
            "slack.message",
            "github.pr_opened",
            "github.issue_opened",
            "github.push",
            "mail.received",
            "webhook",
        ] {
            assert!(outside.contains(&name.to_owned()), "{name}");
        }
        assert_eq!(
            all.len(),
            names("schedule").len() + names("terminal").len() + outside.len()
        );
        let zone = jiff::tz::TimeZone::UTC;
        for one in &all {
            for key in ["kind", "name", "format", "example", "description"] {
                assert!(
                    one[key].as_str().is_some_and(|text| !text.is_empty()),
                    "{one}"
                );
            }
            // Every example is something that can be written.
            let example = one["example"].as_str().unwrap();
            let written = crate::schedule::resolve_once(example, 0, &zone).unwrap();
            let when = When::parse(&written).unwrap_or_else(|e| panic!("{example}: {e}"));
            match one["kind"].as_str().unwrap() {
                "external" => {
                    let When::External(trigger) = when else {
                        panic!("{example}")
                    };
                    assert_eq!(trigger.kind(), one["name"]);
                    assert_eq!(
                        (json!(trigger.source), json!(trigger.event)),
                        (one["source"].clone(), one["event"].clone())
                    );
                    // And every filter it names is one the example could have.
                    let filters = one["filters"].as_array().unwrap();
                    assert!(!filters.is_empty());
                    for key in trigger.filter.keys() {
                        assert!(
                            filters.iter().any(|filter| filter["key"] == key.as_str()),
                            "{example}: {key}"
                        );
                    }
                }
                "terminal" => assert!(matches!(when, When::Event(_)), "{example}"),
                _ => assert!(!when.is_event(), "{example}"),
            }
        }
    }
}
