//! Summaries of conversations (see `crate::summaries`): the job that writes
//! them in the background, `summary.list`, and what a new session is told
//! of them.

use serde_json::json;
use std::time::SystemTime;

use super::memory::{Actor, shown};
use super::{Params, Reply, Service, ServiceError};
use crate::mentions::USER;
use crate::settings::Settings;
use crate::summaries::{self, Said, Summary};
use crate::time;
use crate::timeline::{Entry, Kind, bot_conv, room_conv};

const DEFAULT_SUMMARIES: usize = 20;

/// Who wrote an entry, as a scribe is told.
fn from(author: &str) -> String {
    match author.split_once(':') {
        _ if author == USER => "the person".into(),
        Some(("bot", id)) => format!("the assistant {id}"),
        Some(("channel", _)) => "somebody outside, through a messenger".into(),
        Some(("task", _)) => "a background job".into(),
        Some(("routine", _)) => "a routine".into(),
        _ => author.to_owned(),
    }
}

/// What somebody said, if the entry is that: nothing that was deleted, and
/// nothing of tools or of the daemon.
pub(super) fn said(entry: &Entry) -> Option<Said> {
    if entry.kind != Kind::Text || entry.author == "system" || entry.body["deleted"] == true {
        return None;
    }
    let text = entry.body["text"]
        .as_str()
        .filter(|text| !text.trim().is_empty())?;
    Some(Said {
        seq: entry.seq,
        at: entry.at.clone(),
        from: from(&entry.author),
        text: text.to_owned(),
    })
}

impl Service {
    /// Whether a conversation's file is as it was when `job` last found
    /// nothing to do there. With `done` that is noted for the next look.
    pub(super) fn looked(&self, job: &str, conv: &str, done: bool) -> bool {
        let stamp: (u64, Option<SystemTime>) = self.timeline.stamp(conv);
        let key = format!("{job}:{conv}");
        let mut looked = self.looked.lock().unwrap();
        if done {
            looked.insert(key, stamp);
            return true;
        }
        looked.get(&key) == Some(&stamp)
    }

    /// Whether anything is written in the background: there is a scribe, and
    /// the person did not turn summaries off.
    fn summaries_on(&self) -> bool {
        let off = Settings::load(&self.home).is_ok_and(|settings| settings.summaries_off);
        !self.options.scribe.off() && !off
    }

    /// Writes the summaries that are due: one stretch of each conversation
    /// at a look. Returns how many were written. For the daemon's
    /// background work: the scribe may take a while, and nothing is held
    /// while it writes.
    pub fn summaries_tend(&self) -> usize {
        if !self.summaries_on() {
            return 0;
        }
        let mut written = 0;
        for conv in self.convs() {
            if self.looked("summaries", &conv, false) {
                continue;
            }
            match self.summarize(&conv) {
                Ok(true) => written += 1,
                // Nothing is due until more is said.
                Ok(false) => {
                    self.looked("summaries", &conv, true);
                }
                Err(e) => {
                    eprintln!("nightherd-botd: cannot sum up {conv}: {e}");
                    // Not again until something changes there.
                    self.looked("summaries", &conv, true);
                }
            }
        }
        written
    }

    /// Sums up the next stretch of a conversation, if one is due.
    fn summarize(&self, conv: &str) -> std::io::Result<bool> {
        let entries = self.timeline.entries(conv)?;
        let all: Vec<Said> = entries.iter().filter_map(said).collect();
        let known = summaries::load(&self.home, conv)?;
        let Some(stretch) = summaries::next_stretch(&all, &known) else {
            return Ok(false);
        };
        let earlier = known
            .iter()
            .rfind(|summary| summary.to_seq < stretch[0].seq);
        let input = summaries::summary_input(earlier, stretch);
        let answer = self
            .options
            .scribe
            .write(summaries::SUMMARY_INSTRUCTIONS, &input)?;
        let now = time::rfc3339(self.now());
        let Some(summary) = summaries::summary_read(&answer, conv, stretch, &now) else {
            let error = "the answer was not the one object that was asked for";
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        };
        // Held from the look at the stretch to the summary being kept: a
        // deletion either shows in that look, or removes the summary after
        // (see `summaries_forget`, which holds the store too). The timeline
        // is read with the store held elsewhere as well, and never the other
        // way round, so the two cannot wait for each other.
        let _store = self.store();
        // What was deleted or changed while the scribe wrote is not summed up.
        let now_said: Vec<Said> = self
            .timeline
            .entries(conv)?
            .iter()
            .filter_map(said)
            .collect();
        let still = stretch.iter().all(|one| now_said.contains(one));
        if !still {
            return Ok(true);
        }
        summaries::add(&self.home, summary)?;
        Ok(true)
    }

    /// Removes the summaries that cover an entry which the person deleted
    /// or changed. Not being able to is said, and never keeps the deletion
    /// back. Never called with the store held.
    pub(super) fn summaries_forget(&self, conv: &str, entry: &str) {
        let seq = self
            .timeline
            .get(conv, entry)
            .ok()
            .flatten()
            .map(|entry| entry.seq);
        let Some(seq) = seq else {
            return;
        };
        // Held, so that a summary which is being kept right now is either
        // there to be removed or sees the deletion (see `summarize`).
        let removed = {
            let _store = self.store();
            summaries::forget_covering(&self.home, conv, seq)
        };
        if let Err(e) = removed {
            eprintln!(
                "nightherd-botd: cannot remove the summaries of {conv} that cover {entry}: {e}"
            );
        }
        // To be summed up anew from what is left.
        self.looked
            .lock()
            .unwrap()
            .remove(&format!("summaries:{conv}"));
    }

    /// The newest summaries of a bot's chat, as a session that begins
    /// without the conversation is told them.
    pub(super) fn summaries_told(&self, bot: &str) -> Option<String> {
        let all = summaries::load(&self.home, &bot_conv(bot)).ok()?;
        summaries::told(&all)
    }

    /// `summary.list`: the summaries of a conversation, the oldest first;
    /// with `limit` the newest so many. A bot sees those of its own chat and
    /// of the rooms it is in.
    pub(super) fn summary_list(&self, params: Params) -> Reply {
        params.only(&["conv", "limit", "bot", "as_bot", "caller"])?;
        let actor = self.memory_actor(&params, "summary.list")?;
        let conv = self.conv(&params)?;
        if let Actor::Bot(bot) = &actor {
            let own = conv == bot_conv(bot)
                || self
                    .viewer_rooms(bot)
                    .iter()
                    .any(|room| conv == room_conv(room));
            if !own {
                let error = format!("no conversation {conv:?} of yours");
                return Err(ServiceError::new("not_found", error));
            }
        }
        let limit = params.optional("limit")?.unwrap_or(DEFAULT_SUMMARIES);
        let mut all: Vec<Summary> = summaries::load(&self.home, &conv)?;
        let more = all.len().saturating_sub(limit);
        all.drain(..more);
        shown(json!({ "conv": conv, "summaries": all, "more": more }))
    }
}
