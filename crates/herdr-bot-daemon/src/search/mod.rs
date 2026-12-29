//! One search over what is known and what was said: the facts of memory
//! (see `memory`) and the messages of every conversation (see `timeline`).
//!
//! The index is in memory and derived: it is made from the memory files and
//! the timelines, and brought up to date before every search and whenever
//! the daemon changes one of them. A fact that was forgotten or a message
//! that was deleted or edited is gone from it, or as it reads now, with the
//! next look, and a restart makes all of it anew. Only the vectors of the
//! search by meaning are kept in a file (`.state/search/`, see `embed`),
//! since a model takes a while to make them.
//!
//! A search goes by words (`index`, `text`) and, if the person set up a
//! model on their machine, by meaning. The two orders are merged by
//! reciprocal rank fusion. What has a quoted phrase or an id of the query
//! word for word comes first, and newer things come a little before older
//! ones. Who may see what, and the filters, are applied before anything is
//! ranked.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

use crate::memory::{self, Fact, Scope};
use crate::paths::BotHome;
use crate::time;
use crate::timeline::{self, Timeline};

pub mod embed;
pub mod index;
pub mod text;

use embed::Vectors;
use index::{Doc, Index, Kind, Match};

/// The folder under `.state` with what the search keeps: only vectors.
pub const FOLDER: &str = "search";
/// What reciprocal rank fusion adds to a rank.
const RRF: f32 = 60.0;
/// What a phrase or an id found word for word adds: more than any rank does.
const EXACT: f32 = 1.0;
/// The most that being new adds, and after how many days it is half of that.
const RECENT: f32 = 0.004;
const RECENT_DAYS: f32 = 30.0;
/// How alike a text must be to the query to count by its meaning, and how
/// far below the best one it may be.
const ALIKE_LEAST: f32 = 0.3;
const ALIKE_BELOW_BEST: f32 = 0.2;
/// So many are taken from the order by meaning.
const ALIKE_MOST: usize = 30;
/// A file that changed this lately is read again whatever its time says:
/// some file systems tell times only to the second.
const FRESH: std::time::Duration = std::time::Duration::from_secs(3);
/// How much of a fact's telling words a message must have for the fact to
/// be put before the bot with it.
const RELEVANT: f32 = 2.0;

/// What is asked for.
#[derive(Clone, Debug, Default)]
pub struct Wanted {
    pub query: String,
    /// Only facts, or only what was said. None for both.
    pub kind: Option<Kind>,
    /// Only facts of this category.
    pub category: Option<memory::Category>,
    /// Only what this bot saved, said or was told.
    pub bot: Option<String>,
    /// Only this conversation.
    pub conv: Option<String>,
    /// Only facts about this subject.
    pub subject: Option<String>,
    /// Only from this time on, and up to this one: epoch milliseconds.
    pub since: Option<u64>,
    pub until: Option<u64>,
    /// Only what has the query word for word.
    pub literal: bool,
    /// Not these, by their keys (`<conv>#<entry>`): what was said in the
    /// turn that asks.
    pub without: Vec<String>,
}

/// Who asks: what they may see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Viewer {
    /// Everything.
    Person,
    /// The shared facts, its own notes, its own chat and these rooms.
    Bot { id: String, rooms: Vec<String> },
}

impl Viewer {
    fn sees(&self, doc: &Doc) -> bool {
        let Viewer::Bot { id, rooms } = self else {
            return true;
        };
        match (&doc.fact, &doc.conv) {
            (Some(fact), _) => match &fact.scope {
                Scope::Shared => true,
                Scope::Bot(of) => of == id,
            },
            (None, Some(conv)) => match conv.split_once(':') {
                Some(("bot", of)) => of == id,
                Some(("room", room)) => rooms.iter().any(|known| known == room),
                _ => false,
            },
            (None, None) => false,
        }
    }
}

impl Wanted {
    fn takes(&self, doc: &Doc) -> bool {
        if self.kind.is_some_and(|kind| kind != doc.kind) || self.without.contains(&doc.key) {
            return false;
        }
        if let Some(category) = self.category
            && doc
                .fact
                .as_ref()
                .is_none_or(|fact| fact.category != category)
        {
            return false;
        }
        if let Some(subject) = &self.subject {
            let about = doc.fact.as_ref().and_then(|fact| fact.subject.as_ref());
            if about.is_none_or(|about| !about.to_lowercase().contains(&subject.to_lowercase())) {
                return false;
            }
        }
        if let Some(conv) = &self.conv {
            let learnt = doc.fact.as_ref().and_then(|fact| fact.source.conv.as_ref());
            if doc.conv.as_ref().or(learnt) != Some(conv) {
                return false;
            }
        }
        if let Some(bot) = &self.bot {
            let own = format!("bot:{bot}");
            let theirs = match &doc.fact {
                Some(fact) => {
                    fact.source.by.as_ref() == Some(bot) || fact.scope == Scope::Bot(bot.clone())
                }
                None => doc.conv.as_ref() == Some(&own) || doc.author.as_ref() == Some(&own),
            };
            if !theirs {
                return false;
            }
        }
        self.since.is_none_or(|since| doc.at_ms >= since)
            && self.until.is_none_or(|until| doc.at_ms <= until)
    }
}

/// One thing that was found.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub doc: Doc,
    pub score: f32,
    /// It has a phrase or an id of the query word for word.
    pub exact: bool,
    /// What found it: by its words, by its meaning, or both.
    pub words: bool,
    pub meaning: bool,
}

/// What a file was like when it was last read.
type Stamp = (u64, Option<SystemTime>);

#[derive(Default)]
struct State {
    index: Index,
    /// The timeline of each conversation as it was when it was indexed.
    stamps: HashMap<String, Stamp>,
    vectors: Option<Vectors>,
}

pub struct Search {
    dir: PathBuf,
    state: Mutex<State>,
}

/// The key of a fact in the index, and of a message.
pub fn fact_key(id: &str) -> String {
    format!("fact:{id}")
}

pub fn message_key(conv: &str, entry: &str) -> String {
    format!("{conv}#{entry}")
}

/// A fact as it is found: its words, and whom or what it is about.
fn fact_doc(fact: &Fact) -> Doc {
    let parts = [
        Some(fact.text.as_str()),
        fact.subject.as_deref(),
        fact.kind.as_deref(),
        Some(fact.id.as_str()),
    ];
    let text = parts.into_iter().flatten().collect::<Vec<_>>().join("\n");
    Doc {
        key: fact_key(&fact.id),
        kind: Kind::Fact,
        text,
        at: fact.created_at.clone(),
        at_ms: time::parse(&fact.created_at).unwrap_or_default(),
        fact: Some(fact.clone()),
        conv: None,
        entry: None,
        seq: None,
        author: None,
        outside: false,
    }
}

/// What of a conversation is found: what somebody said there, as the chat
/// shows it. Nothing that was deleted, and nothing of tools or of the daemon.
fn message_doc(entry: &timeline::Entry) -> Option<Doc> {
    if entry.kind != timeline::Kind::Text
        || entry.author == "system"
        || entry.body["deleted"] == true
    {
        return None;
    }
    // A bot's copy of what was said in a room: found in the room itself.
    if entry.conv.starts_with("bot:") && entry.body["room"].is_string() {
        return None;
    }
    let text = entry.body["text"]
        .as_str()
        .filter(|text| !text.trim().is_empty())?;
    Some(Doc {
        key: message_key(&entry.conv, &entry.id),
        kind: Kind::Message,
        text: text.to_owned(),
        at: entry.at.clone(),
        at_ms: time::parse(&entry.at).unwrap_or_default(),
        fact: None,
        conv: Some(entry.conv.clone()),
        entry: Some(entry.id.clone()),
        seq: Some(entry.seq),
        author: Some(entry.author.clone()),
        outside: entry.body["outside"] == true || entry.author.starts_with("channel:"),
    })
}

impl Search {
    pub fn new(home: &BotHome) -> Self {
        Self {
            dir: home.state_dir().join(FOLDER),
            state: Mutex::default(),
        }
    }

    /// Where the vectors are kept.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Brings the index up to what the sources say now: the facts that hold,
    /// and the messages of `convs`, which are all conversations there are.
    /// With `chats` false only the facts are looked at.
    pub fn sync(&self, home: &BotHome, timeline: &Timeline, convs: &[String], chats: bool) {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let mut changed = false;
        // The facts: few, and the person may edit the shared file by hand.
        match memory::everything(home) {
            Ok(facts) => {
                let holding: Vec<Doc> = facts
                    .iter()
                    .filter(|fact| fact.current())
                    .map(fact_doc)
                    .collect();
                let keys: HashSet<&str> = holding.iter().map(|doc| doc.key.as_str()).collect();
                changed |= state
                    .index
                    .retain(|doc| doc.kind != Kind::Fact || keys.contains(doc.key.as_str()))
                    > 0;
                for doc in holding {
                    changed |= state.index.put(doc);
                }
            }
            Err(e) => eprintln!("nightherd-botd: cannot read memory for the search: {e}"),
        }
        if chats {
            // What is no conversation any more: a bot or a room that was deleted.
            let known = |doc: &Doc| doc.conv.as_ref().is_none_or(|conv| convs.contains(conv));
            changed |= state.index.retain(known) > 0;
            state.stamps.retain(|conv, _| convs.contains(conv));
            for conv in convs {
                let stamp = timeline.stamp(conv);
                let fresh = stamp
                    .1
                    .and_then(|at| at.elapsed().ok())
                    .is_none_or(|age| age < FRESH);
                if !fresh && state.stamps.get(conv) == Some(&stamp) {
                    continue;
                }
                let entries = match timeline.entries(conv) {
                    Ok(entries) => entries,
                    Err(e) => {
                        eprintln!("nightherd-botd: cannot read {conv} for the search: {e}");
                        continue;
                    }
                };
                let said: Vec<Doc> = entries.iter().filter_map(message_doc).collect();
                let keys: HashSet<&str> = said.iter().map(|doc| doc.key.as_str()).collect();
                let still =
                    |doc: &Doc| doc.conv.as_ref() != Some(conv) || keys.contains(doc.key.as_str());
                changed |= state.index.retain(still) > 0;
                for doc in said {
                    changed |= state.index.put(doc);
                }
                state.stamps.insert(conv.clone(), stamp);
            }
        }
        // No vector outlives its text. Only after a full look: a look at the
        // facts alone does not know which messages there are.
        if changed && chats {
            let index = &state.index;
            let keep = |key: &str, hash: u64| index.get(key).is_some_and(|doc| doc.hash() == hash);
            match &mut state.vectors {
                Some(vectors) => {
                    vectors.retain(keep);
                }
                None => Vectors::scrub(&self.dir, keep),
            }
        }
    }

    /// How many things can be found, and how many of them by meaning.
    pub fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (
            state.index.len(),
            state.vectors.as_ref().map_or(0, Vectors::len),
        )
    }

    /// What has no vector of `model` yet, the facts first and then the newest
    /// of what was said: at most `most` of them, each as its key, the hash
    /// of its text and the text.
    pub fn unembedded(&self, model: &str, most: usize) -> Vec<(String, u64, String)> {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let vectors = state
            .vectors
            .get_or_insert_with(|| Vectors::at(self.dir.clone()));
        vectors.open(model);
        let mut docs: Vec<&Doc> = state.index.docs().collect();
        docs.sort_by(|a, b| {
            (a.kind == Kind::Message)
                .cmp(&(b.kind == Kind::Message))
                .then_with(|| b.at_ms.cmp(&a.at_ms))
        });
        docs.truncate(embed::MAX_VECTORS);
        let missing = docs
            .into_iter()
            .filter(|doc| !vectors.has(&doc.key, doc.hash()));
        missing
            .take(most)
            .map(|doc| (doc.key.clone(), doc.hash(), embed::clipped(&doc.text)))
            .collect()
    }

    /// Keeps the vectors that a model made, for what is still as it was.
    pub fn embedded(&self, model: &str, made: Vec<(String, u64, Vec<f32>)>) {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let vectors = state
            .vectors
            .get_or_insert_with(|| Vectors::at(self.dir.clone()));
        vectors.open(model);
        for (key, hash, vector) in made {
            if state.index.get(&key).is_some_and(|doc| doc.hash() == hash) {
                vectors.put(&key, hash, &vector);
            }
        }
    }

    /// What `viewer` may see that fits `wanted`, the best first. `meaning`
    /// is the query as a model's vector, with the model's name.
    pub fn find(
        &self,
        wanted: &Wanted,
        viewer: &Viewer,
        meaning: Option<(&str, &[f32])>,
        now: u64,
    ) -> Vec<Hit> {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let query = text::query(&wanted.query, !wanted.literal);
        let allowed = |doc: &Doc| viewer.sees(doc) && wanted.takes(doc);
        let by_words = state.index.search(&query, wanted.literal, allowed);
        let mut found: HashMap<u32, (f32, &Match)> = HashMap::new();
        for (rank, one) in by_words.iter().enumerate() {
            found.insert(one.number, (1.0 / (RRF + rank as f32 + 1.0), one));
        }
        // By meaning: never for what has to be there word for word.
        let mut alike: Vec<(u32, f32)> = Vec::new();
        if let (Some((model, vector)), false) = (meaning, wanted.literal) {
            let vectors = state
                .vectors
                .get_or_insert_with(|| Vectors::at(self.dir.clone()));
            vectors.open(model);
            let asked = embed::of_query(vector);
            for doc in state.index.docs().filter(|doc| allowed(doc)) {
                let Some(kept) = vectors.get(&doc.key, doc.hash()) else {
                    continue;
                };
                let like = embed::alike(&asked, kept);
                if let (true, Some(number)) = (like >= ALIKE_LEAST, state.index.number(&doc.key)) {
                    alike.push((number, like));
                }
            }
            alike.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let best = alike.first().map_or(0.0, |(_, like)| *like);
            alike.retain(|(_, like)| *like >= best - ALIKE_BELOW_BEST);
            alike.truncate(ALIKE_MOST);
        }
        let mut scores: HashMap<u32, (f32, bool, bool, bool)> = HashMap::new();
        for (number, (score, one)) in &found {
            scores.insert(*number, (*score, one.exact, true, false));
        }
        for (rank, (number, _)) in alike.iter().enumerate() {
            let entry = scores.entry(*number).or_insert((0.0, false, false, false));
            entry.0 += 1.0 / (RRF + rank as f32 + 1.0);
            entry.3 = true;
        }
        let mut hits: Vec<Hit> = scores
            .into_iter()
            .filter_map(|(number, (mut score, exact, words, meaning))| {
                let doc = state.index.doc(number)?;
                if exact {
                    score += EXACT;
                }
                let days = now.saturating_sub(doc.at_ms) as f32 / 86_400_000.0;
                score += RECENT / (1.0 + days / RECENT_DAYS);
                Some(Hit {
                    doc: doc.clone(),
                    score,
                    exact,
                    words,
                    meaning,
                })
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.doc.at_ms.cmp(&a.doc.at_ms))
                .then_with(|| a.doc.key.cmp(&b.doc.key))
        });
        hits
    }

    /// The facts that `viewer` may see and that fit a message well: it has
    /// enough of the words that say what they are about, or an id of theirs.
    pub fn relevant(&self, message: &str, viewer: &Viewer, most: usize) -> Vec<Fact> {
        let state = self.state.lock().unwrap();
        let query = text::query(message, true);
        let allowed = |doc: &Doc| doc.kind == Kind::Fact && viewer.sees(doc);
        let found = state.index.search(&query, false, allowed);
        let good = found.iter().filter(|one| one.strength >= RELEVANT);
        let facts = good.filter_map(|one| state.index.doc(one.number)?.fact.clone());
        facts.take(most).collect()
    }
}
