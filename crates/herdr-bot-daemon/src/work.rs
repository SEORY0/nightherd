//! The work tree: what was started from what.
//!
//! Each piece of work knows its parent: the turn a message begins in a bot, a
//! request that one bot hands to another, a subagent or coding job, and the
//! run of a routine. Stopping a bot stops what descends from its work, also in
//! other bots, and leaves alone what those do for themselves (see
//! `service::stops`).
//!
//! `<home>/.state/work.jsonl` has one line per change, each a whole piece as
//! it stood afterwards. A piece is written down when something is started
//! from it or for it, not for every message. What is over and has nothing
//! under it any more is dropped, so the file stays small.
//!
//! Part of the store, whose lock guards the logs.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;

use crate::files::{append_line, read_lines, write_atomic};
use crate::time;

/// Work that was stopped is remembered this long, so that nothing that still
/// comes from it is taken for new.
const KEPT_STOPPED_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A message to a bot, and the turn it begins.
    Turn,
    /// The same, handed over by another bot: a dm, a question, or what it
    /// said in a room.
    Request,
    /// A subagent or a coding job.
    Task,
    /// One run of a routine.
    Run,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Open,
    /// It is being stopped. Nothing new starts from it.
    Stopping,
    /// It was stopped, for good.
    Cancelled,
    /// It came to its own end.
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    /// See [`turn`], [`task`] and [`run`].
    pub id: String,
    pub kind: Kind,
    /// The bot that does it, or whose job or routine it is.
    pub bot: String,
    /// What it was started from. None for what the person or the clock began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub state: State,
    /// The bot whose stop ended it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Where a piece of work comes from: what every job, request between bots
/// and result carries, so that a result finds the conversation it began in
/// and a stop finds all that belongs together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// The conversation in which it began: `bot:<id>` or `room:<id>`.
    pub origin_conv: String,
    /// The piece of work that everything in its tree was started from.
    pub work_tree: String,
}

/// The turn that a message begins in a bot.
pub fn turn(bot: &str, message_id: &str) -> String {
    format!("turn:{bot}:{message_id}")
}

/// A subagent or coding job.
pub fn task(id: &str) -> String {
    format!("task:{id}")
}

/// One run of a routine.
pub fn run(id: &str) -> String {
    format!("run:{id}")
}

/// The bot and the message of a [`turn`].
pub fn turn_of(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix("turn:")?.split_once(':')
}

/// The job of a [`task`].
pub fn task_of(id: &str) -> Option<&str> {
    id.strip_prefix("task:")
}

/// The run of a [`run`].
pub fn run_of(id: &str) -> Option<&str> {
    id.strip_prefix("run:")
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Record {
    Work(Work),
    Dropped(Vec<String>),
}

#[derive(Debug, Serialize, Deserialize)]
struct Line {
    at: String,
    #[serde(flatten)]
    record: Record,
}

pub struct WorkTree {
    path: PathBuf,
    works: BTreeMap<String, Work>,
}

impl WorkTree {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let mut tree = Self {
            path,
            works: BTreeMap::new(),
        };
        let mut lines = 0;
        let path = tree.path.clone();
        read_lines(&path, |line| {
            let line: Line = serde_json::from_slice(line)?;
            tree.apply(line.record);
            lines += 1;
            Ok(())
        })?;
        // Written anew once most of it is history.
        if lines > tree.works.len() * 4 + 100 {
            let mut text = Vec::new();
            for work in tree.works.values() {
                let line = Line {
                    at: work.updated_at.clone(),
                    record: Record::Work(work.clone()),
                };
                serde_json::to_writer(&mut text, &line)?;
                text.push(b'\n');
            }
            write_atomic(&tree.path, &text)?;
        }
        Ok(tree)
    }

    fn apply(&mut self, record: Record) {
        match record {
            Record::Work(work) => drop(self.works.insert(work.id.clone(), work)),
            Record::Dropped(ids) => ids.iter().for_each(|id| drop(self.works.remove(id))),
        }
    }

    /// On an error neither the file nor memory changed.
    fn append(&mut self, record: Record, now: u64) -> io::Result<()> {
        let line = Line {
            at: time::rfc3339(now),
            record,
        };
        append_line(&self.path, &serde_json::to_vec(&line)?)?;
        self.apply(line.record);
        Ok(())
    }

    pub fn all(&self) -> impl Iterator<Item = &Work> {
        self.works.values()
    }

    pub fn find(&self, id: &str) -> Option<&Work> {
        self.works.get(id)
    }

    /// The piece that `id` goes back to: the one with no parent on record.
    /// None for work that is not written down.
    pub fn root(&self, id: &str) -> Option<&Work> {
        let mut work = self.works.get(id)?;
        // No deeper than the tree is large: a record that names itself ends there.
        for _ in 0..self.works.len() {
            match work.parent.as_deref().and_then(|parent| self.works.get(parent)) {
                Some(parent) => work = parent,
                None => break,
            }
        }
        Some(work)
    }

    /// Writes a piece of work down, open. One that is there already stays as
    /// it is; it only learns its parent if it had none.
    pub fn add(
        &mut self,
        id: &str,
        kind: Kind,
        bot: &str,
        parent: Option<String>,
        now: u64,
    ) -> io::Result<Work> {
        let at = time::rfc3339(now);
        let work = match self.works.get(id) {
            Some(known) if known.parent.is_some() || parent.is_none() => return Ok(known.clone()),
            Some(known) => Work {
                parent,
                updated_at: at,
                ..known.clone()
            },
            None => Work {
                id: id.to_owned(),
                kind,
                bot: bot.to_owned(),
                // Nothing is its own beginning.
                parent: parent.filter(|parent| parent != id),
                state: State::Open,
                stopped_by: None,
                created_at: at.clone(),
                updated_at: at,
            },
        };
        self.append(Record::Work(work.clone()), now)?;
        Ok(work)
    }

    /// Whether it is being stopped or was: nothing new starts from it.
    pub fn stopped(&self, id: &str) -> bool {
        let state = self.works.get(id).map(|work| work.state);
        matches!(state, Some(State::Stopping | State::Cancelled))
    }

    /// Whether what comes of a stopped piece is of no use to `bot` any more:
    /// the stop was that bot's own, or what the piece was started from was
    /// stopped with it.
    pub fn silenced(&self, id: &str, bot: &str) -> bool {
        let Some(work) = self.works.get(id).filter(|_| self.stopped(id)) else {
            return false;
        };
        let parent = work.parent.as_deref();
        work.stopped_by.as_deref() == Some(bot) || parent.is_some_and(|parent| self.stopped(parent))
    }

    /// Changes the state of one piece. A stop is noted with the bot it was for.
    pub fn set(&mut self, id: &str, state: State, by: Option<&str>, now: u64) -> io::Result<()> {
        let Some(known) = self.works.get(id) else {
            return Ok(());
        };
        if known.state == state {
            return Ok(());
        }
        let work = Work {
            state,
            stopped_by: by.map(str::to_owned).or_else(|| known.stopped_by.clone()),
            updated_at: time::rfc3339(now),
            ..known.clone()
        };
        self.append(Record::Work(work), now)
    }

    /// `roots` with everything that was started from them, whatever its
    /// state: each piece after the one it was started from.
    pub fn tree(&self, roots: &[String]) -> Vec<String> {
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for work in self.works.values() {
            if let Some(parent) = &work.parent {
                children.entry(parent).or_default().push(&work.id);
            }
        }
        let mut seen = BTreeSet::new();
        let mut order = Vec::new();
        let mut next: Vec<&str> = roots.iter().rev().map(String::as_str).collect();
        while let Some(id) = next.pop() {
            if !seen.insert(id) {
                continue;
            }
            order.push(id.to_owned());
            next.extend(children.get(id).into_iter().flatten().rev());
        }
        order
    }

    /// Drops what is over and has nothing under it: what came to its own
    /// end at once, what was stopped after a while. Returns how many went.
    pub fn prune(&mut self, now: u64) -> io::Result<usize> {
        let mut dropped: Vec<String> = Vec::new();
        loop {
            let parents: BTreeSet<&str> = self
                .works
                .values()
                .filter(|work| !dropped.contains(&work.id))
                .filter_map(|work| work.parent.as_deref())
                .collect();
            let over = |work: &&Work| match work.state {
                State::Open | State::Stopping => false,
                State::Done => true,
                State::Cancelled => {
                    let at = time::parse(&work.updated_at).unwrap_or(0);
                    now.saturating_sub(at) >= KEPT_STOPPED_MS
                }
            };
            let leaves = self.works.values().filter(over);
            let leaves = leaves.filter(|work| !parents.contains(work.id.as_str()));
            let more: Vec<String> = leaves
                .filter(|work| !dropped.contains(&work.id))
                .map(|work| work.id.clone())
                .collect();
            if more.is_empty() {
                break;
            }
            dropped.extend(more);
        }
        if dropped.is_empty() {
            return Ok(0);
        }
        let count = dropped.len();
        self.append(Record::Dropped(dropped), now)?;
        Ok(count)
    }

    /// After a bot is deleted. What it started in others keeps its place.
    pub fn forget_bot(&mut self, bot: &str, now: u64) -> io::Result<()> {
        let own = self.works.values().filter(|work| work.bot == bot);
        let own: Vec<String> = own.map(|work| work.id.clone()).collect();
        if own.is_empty() {
            return Ok(());
        }
        self.append(Record::Dropped(own), now)
    }
}

/// Whether a message of the person asks for nothing but a stop: one of a few
/// short phrases, alone. Anything longer is a message for the bot to read.
pub fn asks_to_stop(text: &str) -> bool {
    const PHRASES: [&str; 22] = [
        "stop",
        "stop all",
        "stop it",
        "stop now",
        "stop everything",
        "stop that",
        "please stop",
        "멈춰",
        "멈춰줘",
        "멈춰 줘",
        "멈춰요",
        "다 멈춰",
        "모두 멈춰",
        "전부 멈춰",
        "그만",
        "그만해",
        "그만 해",
        "그만해줘",
        "그만둬",
        "정지",
        "중지",
        "스톱",
    ];
    // A messenger puts whom a message mentions before it.
    let words = text.split_whitespace();
    let words = words.skip_while(|word| word.starts_with('@') || word.starts_with("<@"));
    let said = words.collect::<Vec<_>>().join(" ").to_lowercase();
    let said = said.trim_end_matches(['.', '!', '~', '。', '！', ' ']);
    PHRASES.contains(&said)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> (tempfile::TempDir, WorkTree) {
        let tmp = tempfile::tempdir().unwrap();
        let tree = WorkTree::open(tmp.path().join("work.jsonl")).unwrap();
        (tmp, tree)
    }

    #[test]
    fn work_knows_what_it_was_started_from_and_survives_reopening() {
        let (tmp, mut tree) = tree();
        let (a, q) = (turn("ada", "m-1"), turn("bob", "m-2"));
        tree.add(&a, Kind::Turn, "ada", None, 1).unwrap();
        tree.add(&q, Kind::Request, "bob", Some(a.clone()), 2)
            .unwrap();
        let job = task("s-1");
        tree.add(&job, Kind::Task, "bob", Some(q.clone()), 3)
            .unwrap();
        tree.add(&turn("bob", "m-9"), Kind::Turn, "bob", None, 4)
            .unwrap();
        // Written down twice, it is there once, and keeps its parent.
        tree.add(&q, Kind::Request, "bob", None, 5).unwrap();
        assert_eq!(tree.find(&q).unwrap().parent, Some(a.clone()));
        assert_eq!(
            tree.tree(std::slice::from_ref(&a)),
            [a.clone(), q.clone(), job.clone()]
        );
        // All of it goes back to the turn that began it.
        assert_eq!(tree.root(&job).unwrap().id, a);
        assert_eq!(tree.root(&turn("bob", "m-9")).unwrap().id, turn("bob", "m-9"));
        assert!(tree.root("task:nobody").is_none());
        assert_eq!(turn_of(&q), Some(("bob", "m-2")));
        assert_eq!(
            (task_of(&job), run_of(&run("r-1"))),
            (Some("s-1"), Some("r-1"))
        );

        tree.set(&q, State::Stopping, Some("ada"), 6).unwrap();
        assert!(tree.stopped(&q) && !tree.stopped(&a) && !tree.stopped("turn:x:y"));
        drop(tree);
        let tree = WorkTree::open(tmp.path().join("work.jsonl")).unwrap();
        assert_eq!(tree.all().count(), 4);
        let known = tree.find(&q).unwrap();
        assert_eq!(
            (known.state, known.stopped_by.as_deref()),
            (State::Stopping, Some("ada"))
        );
    }

    #[test]
    fn what_comes_of_stopped_work_is_of_no_use_to_who_stopped_it() {
        let (_tmp, mut tree) = tree();
        let (a, q, c) = (turn("ada", "m-1"), turn("bob", "m-2"), turn("cy", "m-3"));
        tree.add(&a, Kind::Turn, "ada", None, 1).unwrap();
        tree.add(&q, Kind::Request, "bob", Some(a.clone()), 2)
            .unwrap();
        tree.add(&c, Kind::Request, "cy", Some(q.clone()), 3)
            .unwrap();
        assert!(!tree.silenced(&q, "ada"));
        // Bob alone was stopped: ada still wants to hear of it.
        tree.set(&q, State::Cancelled, Some("bob"), 4).unwrap();
        assert!(!tree.silenced(&q, "ada"));
        // But bob wants nothing from cy any more.
        tree.set(&c, State::Cancelled, Some("bob"), 4).unwrap();
        assert!(tree.silenced(&c, "bob"));
        // Ada was stopped, and all that came of it.
        tree.set(&a, State::Cancelled, Some("ada"), 5).unwrap();
        assert!(tree.silenced(&q, "ada"));
    }

    #[test]
    fn what_is_over_is_dropped_once_nothing_is_under_it() {
        let (tmp, mut tree) = tree();
        let (a, q, job) = (turn("ada", "m-1"), turn("bob", "m-2"), task("s-1"));
        tree.add(&a, Kind::Turn, "ada", None, 1).unwrap();
        tree.add(&q, Kind::Request, "bob", Some(a.clone()), 2)
            .unwrap();
        tree.add(&job, Kind::Task, "bob", Some(q.clone()), 3)
            .unwrap();
        tree.set(&a, State::Done, None, 4).unwrap();
        tree.set(&q, State::Done, None, 4).unwrap();
        // The job still runs, so what led to it stays.
        assert_eq!(tree.prune(5).unwrap(), 0);
        tree.set(&job, State::Done, None, 6).unwrap();
        assert_eq!(tree.prune(7).unwrap(), 3);
        assert_eq!(tree.all().count(), 0);
        // What was stopped is kept for a while.
        tree.add(&a, Kind::Turn, "ada", None, 10).unwrap();
        tree.set(&a, State::Cancelled, Some("ada"), 10).unwrap();
        assert_eq!(tree.prune(10 + KEPT_STOPPED_MS - 1).unwrap(), 0);
        assert!(tree.stopped(&a));
        assert_eq!(tree.prune(10 + KEPT_STOPPED_MS).unwrap(), 1);
        drop(tree);
        let tree = WorkTree::open(tmp.path().join("work.jsonl")).unwrap();
        assert_eq!(tree.all().count(), 0);
    }

    #[test]
    fn only_a_short_phrase_alone_asks_for_a_stop() {
        for stop in [
            "stop",
            "Stop!",
            " STOP ALL. ",
            "멈춰",
            "그만!",
            "멈춰 줘",
            "<@U1> stop",
            "@ada 그만",
            "stop  everything",
        ] {
            assert!(asks_to_stop(stop), "{stop}");
        }
        for other in [
            "stop the server on port 80",
            "don't stop",
            "그만큼 해 줘",
            "멈춰 있는 빌드를 봐 줘",
            "",
            "stop?",
            "how do I stop it",
        ] {
            assert!(!asks_to_stop(other), "{other}");
        }
    }
}
