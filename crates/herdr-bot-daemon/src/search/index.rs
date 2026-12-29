//! The inverted index: for each term the documents that have it, and how
//! often. Kept in memory and made from the sources (see `search`), so that
//! nothing which was forgotten or deleted stays in a file of its own.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use super::text::{self, Query};
use crate::memory::Fact;

/// What a document is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A fact of memory, as it holds now.
    Fact,
    /// Something that was said in a conversation.
    Message,
}

/// One thing that can be found.
#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    /// `fact:<id>` or `<conv>#<entry>`.
    pub key: String,
    pub kind: Kind,
    /// What is searched: a fact's words with its subject, or what was said.
    pub text: String,
    /// When it was saved or said.
    pub at: String,
    pub at_ms: u64,
    /// The fact itself.
    pub fact: Option<Fact>,
    /// Where a message is: its conversation, entry and place there.
    pub conv: Option<String>,
    pub entry: Option<String>,
    pub seq: Option<u64>,
    /// Who said it: `user`, `bot:<id>`...
    pub author: Option<String>,
    /// It came from somebody outside.
    pub outside: bool,
}

impl Doc {
    /// What tells one state of its text from another.
    pub fn hash(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.text.hash(&mut hasher);
        hasher.finish()
    }
}

struct Stored {
    doc: Doc,
    /// Its text as phrases are looked for in it.
    plain: String,
    /// Each of its terms once.
    terms: Vec<String>,
    length: u32,
}

/// How one document did against a query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Match {
    pub number: u32,
    pub score: f32,
    /// How much of the query's telling words it has (see `text::telling`).
    pub strength: f32,
    /// It has a phrase or an id of the query word for word.
    pub exact: bool,
}

#[derive(Default)]
pub struct Index {
    numbers: HashMap<String, u32>,
    docs: HashMap<u32, Stored>,
    postings: HashMap<String, HashMap<u32, u16>>,
    next: u32,
    /// The terms of all documents together, for their mean length.
    length: u64,
}

const K1: f32 = 1.2;
const B: f32 = 0.75;

impl Index {
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&Doc> {
        let number = self.numbers.get(key)?;
        self.docs.get(number).map(|stored| &stored.doc)
    }

    /// The number a document has while it is in the index.
    pub fn number(&self, key: &str) -> Option<u32> {
        self.numbers.get(key).copied()
    }

    pub fn doc(&self, number: u32) -> Option<&Doc> {
        self.docs.get(&number).map(|stored| &stored.doc)
    }

    pub fn docs(&self) -> impl Iterator<Item = &Doc> {
        self.docs.values().map(|stored| &stored.doc)
    }

    /// Adds a document, or puts it in the place of the one with its key.
    /// Returns whether anything changed.
    pub fn put(&mut self, doc: Doc) -> bool {
        if self.get(&doc.key) == Some(&doc) {
            return false;
        }
        self.remove(&doc.key);
        let number = self.next;
        self.next += 1;
        let all = text::terms(&doc.text);
        let length = all.len() as u32;
        let mut counts: HashMap<String, u16> = HashMap::new();
        for term in all {
            let count = counts.entry(term).or_default();
            *count = count.saturating_add(1);
        }
        let mut terms = Vec::with_capacity(counts.len());
        for (term, count) in counts {
            self.postings
                .entry(term.clone())
                .or_default()
                .insert(number, count);
            terms.push(term);
        }
        self.length += u64::from(length);
        self.numbers.insert(doc.key.clone(), number);
        let plain = text::normalized(&doc.text);
        self.docs.insert(
            number,
            Stored {
                doc,
                plain,
                terms,
                length,
            },
        );
        true
    }

    /// Takes a document out, with every term that led to it.
    pub fn remove(&mut self, key: &str) -> bool {
        let Some(number) = self.numbers.remove(key) else {
            return false;
        };
        let Some(stored) = self.docs.remove(&number) else {
            return false;
        };
        for term in &stored.terms {
            if let Some(having) = self.postings.get_mut(term) {
                having.remove(&number);
                if having.is_empty() {
                    self.postings.remove(term);
                }
            }
        }
        self.length -= u64::from(stored.length);
        true
    }

    /// Keeps only the documents that `keep` says.
    pub fn retain(&mut self, keep: impl Fn(&Doc) -> bool) -> usize {
        let gone: Vec<String> = self
            .docs()
            .filter(|doc| !keep(doc))
            .map(|doc| doc.key.clone())
            .collect();
        for key in &gone {
            self.remove(key);
        }
        gone.len()
    }

    /// The documents among those that `allowed` lets through that have
    /// something of the query, the best first. With `literal` only those
    /// that have all of it word for word.
    pub fn search(
        &self,
        query: &Query,
        literal: bool,
        allowed: impl Fn(&Doc) -> bool,
    ) -> Vec<Match> {
        let count = self.docs.len().max(1) as f32;
        let mean = (self.length as f32 / count).max(1.0);
        let mut scores: HashMap<u32, (f32, f32)> = HashMap::new();
        let mut looked: HashMap<u32, bool> = HashMap::new();
        for (term, weight) in &query.terms {
            let Some(having) = self.postings.get(term) else {
                continue;
            };
            let rarity =
                (1.0 + (count - having.len() as f32 + 0.5) / (having.len() as f32 + 0.5)).ln();
            let telling = text::telling(term);
            for (number, times) in having {
                let Some(stored) = self.docs.get(number) else {
                    continue;
                };
                if !*looked
                    .entry(*number)
                    .or_insert_with(|| allowed(&stored.doc))
                {
                    continue;
                }
                let times = f32::from(*times);
                let long = 1.0 - B + B * stored.length as f32 / mean;
                let score = weight * rarity * times * (K1 + 1.0) / (times + K1 * long);
                let entry = scores.entry(*number).or_default();
                entry.0 += score;
                if telling {
                    entry.1 += weight;
                }
            }
        }
        // A phrase may have none of the query's terms in the index's sense:
        // look through what is allowed for it.
        if literal || !query.phrases.is_empty() {
            for (number, stored) in &self.docs {
                if !scores.contains_key(number)
                    && allowed(&stored.doc)
                    && self.word_for_word(stored, query, literal)
                {
                    scores.insert(*number, (0.0, 0.0));
                }
            }
        }
        let mut matches: Vec<Match> = scores
            .into_iter()
            .filter_map(|(number, (score, strength))| {
                let stored = self.docs.get(&number)?;
                let exact = self.word_for_word(stored, query, literal);
                (exact || !literal).then_some(Match {
                    number,
                    score,
                    strength,
                    exact,
                })
            })
            .collect();
        matches.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.number.cmp(&b.number))
        });
        matches
    }

    /// Whether a document has what the query asks for word for word: one of
    /// its phrases or ids, or with `literal` all of it as it was written.
    fn word_for_word(&self, stored: &Stored, query: &Query, literal: bool) -> bool {
        if literal {
            return !query.plain.is_empty() && stored.plain.contains(&query.plain);
        }
        let number = self.numbers.get(&stored.doc.key);
        let has_id = |id: &String| {
            let having = self.postings.get(id);
            number.is_some_and(|number| having.is_some_and(|having| having.contains_key(number)))
        };
        query
            .phrases
            .iter()
            .any(|phrase| stored.plain.contains(phrase))
            || query.ids.iter().any(has_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(key: &str, text: &str) -> Doc {
        Doc {
            key: key.into(),
            kind: Kind::Message,
            text: text.into(),
            at: "2026-12-22T00:00:00.000Z".into(),
            at_ms: 0,
            fact: None,
            conv: Some("bot:ada".into()),
            entry: Some(key.into()),
            seq: None,
            author: None,
            outside: false,
        }
    }

    fn keys(index: &Index, asked: &str, literal: bool) -> Vec<String> {
        let query = text::query(asked, true);
        let found = index.search(&query, literal, |_| true);
        found
            .iter()
            .map(|found| index.doc(found.number).unwrap().key.clone())
            .collect()
    }

    #[test]
    fn documents_are_found_replaced_and_removed() {
        let mut index = Index::default();
        assert!(index.put(doc("a", "환불은 다음 주 화요일까지 처리하기로 했어요")));
        assert!(index.put(doc("b", "The launch moved to May, ticket PAY-2291")));
        assert!(index.put(doc("c", "Ticket PAY-229 is closed")));
        assert!(!index.put(doc("a", "환불은 다음 주 화요일까지 처리하기로 했어요")));
        assert_eq!(keys(&index, "환불 처리", false), ["a"]);
        assert_eq!(keys(&index, "돈 돌려받는 건 언제", false), ["a"]);
        // An id is one word: PAY-229 is not PAY-2291.
        assert_eq!(keys(&index, "PAY-2291", false)[0], "b");
        let query = text::query("PAY-2291", true);
        let exact: Vec<bool> = index
            .search(&query, false, |_| true)
            .iter()
            .map(|found| found.exact)
            .collect();
        assert_eq!(exact.iter().filter(|exact| **exact).count(), 1);
        assert_eq!(keys(&index, "moved to may", true), ["b"]);
        assert_eq!(keys(&index, "moved to june", true), [] as [&str; 0]);
        // Only what is allowed is looked at.
        let query = text::query("ticket", true);
        let found = index.search(&query, false, |doc| doc.key != "b");
        assert_eq!(found.len(), 1);
        // Another text in its place, and gone for good.
        assert!(index.put(doc("a", "Nothing about that any more")));
        assert_eq!(keys(&index, "환불", false), [] as [&str; 0]);
        assert!(index.remove("b") && !index.remove("b"));
        assert_eq!(keys(&index, "launch", false), [] as [&str; 0]);
        assert_eq!(index.retain(|doc| doc.key == "a"), 1);
        assert_eq!(index.len(), 1);
        assert!(!index.postings.contains_key("ticket"));
    }
}
