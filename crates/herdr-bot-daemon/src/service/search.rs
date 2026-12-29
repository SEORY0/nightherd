//! `search`: one search over memory and earlier conversations (see
//! `crate::search` for how things are found and ranked).
//!
//! The person finds everything. A bot finds the shared facts, its own notes,
//! its own chat and the rooms it is in: never another bot's notes or chat.
//! What is found is shown as the chats show it, with anything that looks
//! like a secret masked, and with where it is, so that a window can open the
//! conversation at that entry.
//!
//! The vectors for the search by meaning are made in the background
//! ([`Service::search_embed`]), by the model the person set up on their own
//! machine (`settings`), and never while a request waits. Only the query
//! itself is embedded when it is asked, and if that fails the search goes by
//! words alone.

use serde_json::{Value, json};
use std::sync::Arc;

use super::memory::{Actor, shown};
use super::{Params, Reply, Service, ServiceError, to_json};
use crate::memory::Category;
use crate::registry;
use crate::search::embed::{self, Embedder};
use crate::search::index::Kind;
use crate::search::{Hit, Viewer, Wanted};
use crate::settings::Settings;
use crate::time;
use crate::timeline::{bot_conv, hide_secrets, room_conv};

const DEFAULT_RESULTS: usize = 20;
const MAX_RESULTS: usize = 100;
/// How much of a message a result shows.
const SHOWN_CHARS: usize = 400;
/// So many texts are given to the model at once, and so many times in one look.
const EMBED_BATCH: usize = 16;
const EMBED_ROUNDS: usize = 8;
/// So many facts are put before a bot with a message, and so much of each.
const RELEVANT_FACTS: usize = 3;
const RELEVANT_CHARS: usize = 240;

fn invalid(message: impl Into<String>) -> ServiceError {
    ServiceError::new("invalid", message)
}

/// A time as a filter names it: as the daemon writes times, without the
/// milliseconds, or a day (`2026-12-22`, in UTC), which with `end` is its
/// last moment.
fn when(text: &str, end: bool) -> Result<u64, ServiceError> {
    let text = text.trim();
    let full = match text.len() {
        _ if !text.is_ascii() => String::new(),
        10 if end => format!("{text}T23:59:59.999Z"),
        10 => format!("{text}T00:00:00.000Z"),
        20 => format!("{}.{}Z", &text[..19], if end { "999" } else { "000" }),
        _ => text.to_owned(),
    };
    let marks = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'.'),
        (23, b'Z'),
    ];
    let sound = full.len() == 24 && marks.iter().all(|(at, mark)| full.as_bytes()[*at] == *mark);
    // No thirteenth month and no 45th day, which would be read as a later date.
    let within = |at: usize, most: u32| {
        full.get(at..at + 2)
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| n <= most)
    };
    let sound = sound
        && within(5, 12)
        && within(8, 31)
        && within(11, 23)
        && within(14, 59)
        && within(17, 59);
    let sound = sound && !full[5..7].eq("00") && !full[8..10].eq("00");
    sound.then(|| time::parse(&full)).flatten().ok_or_else(|| {
        invalid(format!(
            "{text:?} is not a time: use 2026-12-22 or 2026-12-22T09:00:00Z"
        ))
    })
}

/// The start of what was said, around nothing: results are short.
fn snippet(text: &str) -> String {
    let start: String = text.chars().take(SHOWN_CHARS).collect();
    let more = if start.len() < text.len() { "…" } else { "" };
    format!("{start}{more}")
}

impl Service {
    /// The rooms a bot is in.
    pub(super) fn viewer_rooms(&self, bot: &str) -> Vec<String> {
        let store = self.store();
        let rooms = store.rooms.list().filter(|room| room.has(bot));
        rooms.map(|room| room.id.clone()).collect()
    }

    /// What `actor` may find.
    fn viewer(&self, actor: &Actor) -> Viewer {
        match actor {
            Actor::Person => Viewer::Person,
            Actor::Bot(bot) => Viewer::Bot {
                id: bot.clone(),
                rooms: self.viewer_rooms(bot),
            },
        }
    }

    /// Brings the index up to what memory and the chats say now. Called
    /// before every search, and after the daemon removed something: what is
    /// gone is then gone from the search too, with its vector. Never called
    /// with the store held.
    pub(super) fn search_refresh(&self) {
        let convs = self.convs();
        self.search.sync(&self.home, &self.timeline, &convs, true);
    }

    /// The model for the search by meaning: what this service was opened
    /// with, or what the person set up. None without one, or with one that
    /// cannot be used.
    fn embedder(&self) -> Option<Arc<dyn Embedder>> {
        if let Some(given) = &self.options.embedder {
            return Some(given.clone());
        }
        let config = Settings::load(&self.home).ok()?.embedder?;
        match config.embedder() {
            Ok(embedder) => Some(Arc::from(embedder)),
            Err(e) => {
                eprintln!("nightherd-botd: the embedder of the settings cannot be used: {e}");
                None
            }
        }
    }

    /// Makes vectors for what has none yet, a few batches at a time. Returns
    /// how many were made. For the daemon's background work; a model that
    /// does not answer is tried again at the next look.
    pub fn search_embed(&self) -> usize {
        let Some(embedder) = self.embedder() else {
            return 0;
        };
        self.search_refresh();
        let model = embedder.model();
        let mut made = 0;
        for _ in 0..EMBED_ROUNDS {
            let missing = self.search.unembedded(&model, EMBED_BATCH);
            if missing.is_empty() {
                break;
            }
            let texts: Vec<String> = missing.iter().map(|(_, _, text)| text.clone()).collect();
            let vectors = match embedder.embed(&texts, embed::EMBED_WAIT) {
                Ok(vectors) if vectors.len() == texts.len() => vectors,
                Ok(_) => break,
                Err(e) => {
                    eprintln!(
                        "nightherd-botd: the embedder did not answer, so the search goes by words for now: {e}"
                    );
                    break;
                }
            };
            made += vectors.len();
            let keyed = missing.into_iter().zip(vectors);
            let keyed = keyed.map(|((key, hash, _), vector)| (key, hash, vector));
            self.search.embedded(&model, keyed.collect());
        }
        // More to make, and the model answers: on at the daemon's next look.
        if made > 0 && !self.search.unembedded(&model, 1).is_empty() {
            self.background_soon();
        }
        made
    }

    /// `embedder.status`: whether search goes by meaning too, and what there
    /// is on this machine to turn that on with. For the window, which shows
    /// it beside the search and in the settings. Only this machine is asked:
    /// the Ollama of the settings, of `url`, or where one usually listens.
    ///
    /// `on` says that a model is set, and `ready` that it is there to be
    /// asked (not known for a program of the person's, which is not run for
    /// this). `suggested` is a model for many languages that the Ollama has,
    /// and `needs` says what to install when there is none.
    pub(super) fn embedder_status(&self, params: Params) -> Reply {
        params.only(&["url", "caller"])?;
        self.person_only(&params)?;
        let set = Settings::load(&self.home)?.embedder;
        let asked = params.optional::<String>("url")?;
        let url = asked.unwrap_or_else(|| match &set {
            Some(embed::Config::Ollama { url, .. }) => url.clone(),
            _ => embed::OLLAMA_URL.to_owned(),
        });
        let installed = match embed::ollama_models(&url, embed::LOOK_WAIT) {
            Ok(models) => Some(models),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => return Err(e.into()),
            Err(_) => None,
        };
        let models: Vec<&String> = installed.iter().flatten().collect();
        let embedding: Vec<&str> = models
            .iter()
            .filter(|name| embed::embeds(name))
            .map(|name| embed::plain(name))
            .collect();
        let many: Vec<&str> = embedding
            .iter()
            .copied()
            .filter(|name| embed::multilingual(name))
            .collect();
        let get = format!("ollama pull {}", embed::SUGGESTED_MODEL);
        let (ready, problem) = match &set {
            None => (json!(false), None),
            Some(embed::Config::Command { .. }) => (Value::Null, None),
            Some(embed::Config::Ollama { model, .. }) => match &installed {
                None => {
                    let problem = format!(
                        "No Ollama answers at {url}, so search goes by words for now. Start Ollama, or turn search by meaning off."
                    );
                    (json!(false), Some(problem))
                }
                Some(_)
                    if models
                        .iter()
                        .any(|name| embed::plain(name) == embed::plain(model)) =>
                {
                    (json!(true), None)
                }
                Some(_) => {
                    let problem = format!(
                        "The Ollama at {url} has no model {model}, so search goes by words for now. Get it with: ollama pull {model}"
                    );
                    (json!(false), Some(problem))
                }
            },
        };
        let needs = match (&installed, many.is_empty()) {
            (_, false) => None,
            (None, _) => Some(format!(
                "Search by meaning needs an embedding model for many languages that runs on this machine. Install Ollama (ollama.com), start it, and get a model with: {get}. Nothing of your chats leaves this machine for it."
            )),
            (Some(_), _) => Some(format!(
                "Ollama runs here, but has no embedding model for many languages. Get one with: {get}"
            )),
        };
        self.search_refresh();
        let (texts, vectors) = self.search.counts();
        Ok(json!({
            "on": set.is_some(),
            "embedder": set,
            "ready": ready,
            "problem": problem,
            "ollama": {
                "url": url, "running": installed.is_some(),
                "models": embedding, "multilingual": many,
            },
            "suggested": many.first().map(|model| json!({ "kind": "ollama", "model": model, "url": url })),
            "needs": needs,
            "get": get,
            "texts": texts,
            "vectors": if set.is_some() { vectors } else { 0 },
        }))
    }

    /// `search`: what is known and what was said, by words and by meaning.
    /// `scope` is `all` (the default), `memory`, `chats`, or a category of
    /// memory. `bot`, `conv`, `since` and `until` narrow it down, and
    /// `literal` finds only what has the query word for word, and `past`
    /// leaves out what was said in the turn the bot that asks is at.
    pub(super) fn search(&self, params: Params) -> Reply {
        let known = [
            "query", "scope", "bot", "conv", "since", "until", "literal", "subject", "limit",
            "past", "as_bot", "caller",
        ];
        params.only(&known)?;
        let actor = self.memory_actor(&params, "search")?;
        let query = params.text("query")?;
        if query.trim().is_empty() {
            return Err(invalid("say what to look for"));
        }
        let scope = params.optional::<String>("scope")?;
        let (kind, category) = match scope.as_deref() {
            None | Some("all") => (None, None),
            Some("memory") => (Some(Kind::Fact), None),
            Some("chats" | "conversations") => (Some(Kind::Message), None),
            Some(word) => match word.parse::<Category>() {
                Ok(category) => (Some(Kind::Fact), Some(category)),
                Err(_) => {
                    let error = format!(
                        "unknown scope {word:?}: use all, memory, chats, or a category (profile, rule, world, project, bot)"
                    );
                    return Err(invalid(error));
                }
            },
        };
        // For the person a bot to narrow it down to; a bot is itself.
        let bot = match &actor {
            Actor::Person => params.optional::<String>("bot")?,
            Actor::Bot(_) => None,
        };
        if let Some(bot) = bot.as_deref().or(actor.bot()) {
            registry::load(&self.home, bot)?;
        }
        let conv = params.optional::<String>("conv")?;
        let viewer = self.viewer(&actor);
        if let (Some(conv), Viewer::Bot { id, rooms }) = (&conv, &viewer) {
            let own = *conv == bot_conv(id) || rooms.iter().any(|room| *conv == room_conv(room));
            if !own {
                // Whether there is such a conversation is not said.
                let error = format!("no conversation {conv:?} of yours");
                return Err(ServiceError::new("not_found", error));
            }
        }
        let since = params.optional::<String>("since")?;
        let until = params.optional::<String>("until")?;
        let wanted = Wanted {
            query: query.clone(),
            kind,
            category,
            bot,
            conv,
            subject: params.optional("subject")?,
            since: since.map(|since| when(&since, false)).transpose()?,
            until: until.map(|until| when(&until, true)).transpose()?,
            literal: params.flag("literal")?,
            // A bot that looks for what was said earlier does not find the
            // turn it is at, which it has before it anyway.
            without: match (&actor, params.flag("past")?) {
                (Actor::Bot(bot), true) => self.turn_said(bot),
                _ => Vec::new(),
            },
        };
        let limit = params.optional("limit")?.unwrap_or(DEFAULT_RESULTS);
        let limit = limit.clamp(1, MAX_RESULTS);
        self.search_refresh();
        // The query by its meaning, if there is a model and anything to compare with.
        let meant = match (self.embedder(), wanted.literal) {
            (Some(embedder), false) => {
                let text = [embed::clipped(&query)];
                let vector = embedder.embed(&text, embed::QUERY_WAIT);
                let vector = vector.ok().and_then(|mut vectors| vectors.pop());
                vector.map(|vector| (embedder.model(), vector))
            }
            _ => None,
        };
        let meaning = meant
            .as_ref()
            .map(|(model, vector)| (model.as_str(), vector.as_slice()));
        let (_, kept) = self.search.counts();
        let hits = self.search.find(&wanted, &viewer, meaning, self.now());
        // Vectors that no longer fit the model were dropped: made anew at
        // the daemon's next look.
        if self.search.counts().1 < kept {
            self.background_soon();
        }
        let more = hits.len().saturating_sub(limit);
        let results: Vec<Value> = hits
            .iter()
            .take(limit)
            .map(|hit| self.result(hit))
            .collect::<Result<_, _>>()?;
        shown(json!({
            "query": query, "results": results, "more": more, "semantic": meant.is_some(),
        }))
    }

    /// One result as it is answered: a fact, or a message with where it is.
    fn result(&self, hit: &Hit) -> Result<Value, ServiceError> {
        let doc = &hit.doc;
        let by: Vec<&str> = [(hit.words, "words"), (hit.meaning, "meaning")]
            .into_iter()
            .filter_map(|(so, word)| so.then_some(word))
            .collect();
        let mut result = json!({ "score": hit.score, "exact": hit.exact, "by": by, "at": doc.at });
        match &doc.fact {
            Some(fact) => {
                result["kind"] = json!("fact");
                result["fact"] = to_json(fact)?;
                // Where it was learnt, if a chat is known for it.
                if let (Some(conv), Some(entry)) = (&fact.source.conv, &fact.source.entry) {
                    result["open"] = json!({ "conv": conv, "entry": entry });
                }
            }
            None => {
                result["kind"] = json!("message");
                result["conv"] = json!(doc.conv);
                result["entry"] = json!(doc.entry);
                result["seq"] = json!(doc.seq);
                result["author"] = json!(doc.author);
                result["text"] = json!(snippet(&doc.text));
                if doc.outside {
                    result["outside"] = json!(true);
                }
                result["open"] = json!({ "conv": doc.conv, "entry": doc.entry, "seq": doc.seq });
            }
        }
        // Also what this process has of the vault, as the chats hide it.
        hide_secrets(&mut result);
        Ok(result)
    }

    /// The line after "Possibly relevant memory:" for the message that
    /// begins a bot's turn: the facts it may see that fit what the message
    /// says well. None when nothing does. By words only, so that no turn
    /// waits for a model. Never called with the store held.
    pub(super) fn relevant_memory(&self, bot: &str, message: &str) -> Option<String> {
        if message.trim().is_empty() {
            return None;
        }
        self.search.sync(&self.home, &self.timeline, &[], false);
        let viewer = Viewer::Bot {
            id: bot.to_owned(),
            rooms: Vec::new(),
        };
        let facts = self.search.relevant(message, &viewer, RELEVANT_FACTS);
        if facts.is_empty() {
            return None;
        }
        let lines = facts.iter().map(|fact| {
            let text: String = fact.text.chars().take(RELEVANT_CHARS).collect();
            let more = if text.len() < fact.text.len() {
                "…"
            } else {
                ""
            };
            format!("[{}] {text}{more}", fact.id)
        });
        let line = lines.collect::<Vec<_>>().join("; ");
        let mut line = json!(line);
        hide_secrets(&mut line);
        line.as_str().map(str::to_owned)
    }

    /// The same for a bot in a terminal: a line below the message that is typed.
    pub(super) fn relevant_typed(&self, bot: &str, message: &str) -> String {
        match self.relevant_memory(bot, message) {
            Some(facts) => format!("\n[nightherd] Possibly relevant memory: {facts}"),
            None => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_takes_a_day_or_a_time() {
        let day = time::parse("2026-12-22T00:00:00.000Z").unwrap();
        assert_eq!(when("2026-12-22", false).unwrap(), day);
        assert_eq!(when("2026-12-22", true).unwrap(), day + 86_399_999);
        assert_eq!(
            when("2026-12-22T09:00:00Z", false).unwrap(),
            day + 9 * 3_600_000
        );
        assert_eq!(
            when(" 2026-12-22T09:00:00.250Z ", true).unwrap(),
            day + 9 * 3_600_000 + 250
        );
        for odd in [
            "yesterday",
            "2026-12",
            "2026/12/22",
            "민지민지민지민",
            "2026-13-01",
            "2026-12-45",
            "2026-00-10",
            "2026-12-22T25:00:00Z",
        ] {
            assert!(when(odd, false).is_err(), "{odd}");
        }
        assert_eq!(snippet("short"), "short");
        assert!(snippet(&"가".repeat(SHOWN_CHARS + 1)).ends_with('…'));
    }
}
