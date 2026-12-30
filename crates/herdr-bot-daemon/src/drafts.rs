//! Drafts: what a bot prepared to go out (a mail, a post, a message) and only
//! the person sends. `<home>/.state/drafts.jsonl` has a line per change, with
//! the whole draft as it stood afterwards. Part of the store, whose lock
//! guards the file.
//!
//! A draft is `pending` until the person sends or discards it. Sending ends
//! as `sent`, `failed`, or `unsure` when nobody can tell whether it went out;
//! an unsure one is never sent again by itself.
//!
//! What waits in a channel's outbox (see `channels::store`) is a draft too, of
//! kind `channel`: [`of_outgoing`] shows it as one, and the same commands
//! settle it. A draft that names a connected app ([`Link`]: a mail for Gmail,
//! a message for Slack) is sent by the daemon with that app's tool when the
//! person sends it, as they last changed it. Other drafts have nothing that
//! delivers them: the person sends such a draft themselves and marks it as
//! done.
//!
//! Every draft of a bot is an entry of kind `draft` in that bot's timeline,
//! under the draft's own id, and is updated there as it changes.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crate::channels::store::{OutState, Outgoing};
use crate::files::{append_line, read_lines, write_atomic};
use crate::store::new_id;
use crate::time;
use crate::timeline::{Kind, MAX_APPROVAL_BYTES, NewEntry, Timeline, bot_conv, clip};

/// The kind of the drafts that are a channel's outbox. No other draft has it.
pub const CHANNEL: &str = "channel";
/// Drafts of one bot that wait for the person.
pub const MAX_PENDING: usize = 20;
pub const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 500;
/// Settled drafts that are kept.
const KEPT: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftState {
    /// For the person to send, change or discard.
    Pending,
    /// On its way. A draft that is found so when the file is opened was
    /// on its way when the daemon ended: it is `unsure` then.
    Sending,
    Sent,
    Discarded,
    Failed,
    /// It may have gone out; only the person can say whether to send it again.
    Unsure,
}

impl DraftState {
    /// Whether the person has something to decide about it.
    pub fn waits(self) -> bool {
        matches!(self, Self::Pending | Self::Failed | Self::Unsure)
    }

    pub fn settled(self) -> bool {
        matches!(self, Self::Sent | Self::Discarded)
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Discarded => "discarded",
            Self::Failed => "failed",
            Self::Unsure => "unsure",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub id: String,
    /// The same thing is not drafted twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Whose it is; none for the person's own.
    pub bot: Option<String>,
    /// What it is: `email`, `message`, `post`... or `channel`.
    pub kind: String,
    /// Where it would go: an address, a name, a link.
    pub target: String,
    pub title: String,
    pub body: String,
    pub state: DraftState,
    /// Why the person should look twice before sending it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// How it ended, or why it did not go out.
    pub outcome: Option<String>,
    /// The turn of the bot that it was made in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// The person was told that it waits for them.
    #[serde(default)]
    pub told: bool,
    /// The connected app that sends it, if one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector: Option<Link>,
    pub created: String,
    pub updated: String,
}

/// How a draft goes out through a connected app: which plugin, which of its
/// tools, and what that tool is given beside the draft's own target, title
/// and body. Never a secret: the app's token is in the vault.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub plugin: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub args: Map<String, Value>,
}

/// What somebody asks to be drafted.
#[derive(Clone, Debug, Default)]
pub struct NewDraft {
    pub key: Option<String>,
    pub bot: Option<String>,
    pub kind: String,
    pub target: String,
    pub title: String,
    pub body: String,
    pub warning: Option<String>,
    pub turn: Option<String>,
    pub connector: Option<Link>,
}

pub struct Drafts {
    path: PathBuf,
    /// By id, so oldest first.
    drafts: BTreeMap<String, Draft>,
    timeline: Arc<Timeline>,
}

impl Drafts {
    pub fn open(path: PathBuf, timeline: Arc<Timeline>) -> io::Result<Self> {
        let mut drafts = BTreeMap::new();
        let mut lines = 0;
        read_lines(&path, |line| {
            let draft: Draft = serde_json::from_slice(line)?;
            drafts.insert(draft.id.clone(), draft);
            lines += 1;
            Ok(())
        })?;
        let mut all = Self {
            path,
            drafts,
            timeline,
        };
        all.compact(lines)?;
        // What was on its way when the daemon ended may have gone out.
        let on_the_way = |draft: &&Draft| draft.state == DraftState::Sending;
        let stuck: Vec<String> = all.drafts.values().filter(on_the_way).map(|draft| draft.id.clone()).collect();
        for id in stuck {
            all.change(&id, time::now_ms(), |draft| {
                draft.state = DraftState::Unsure;
                draft.outcome = Some("Nightherd ended while it was being sent".into());
            })?;
        }
        Ok(all)
    }

    /// Drops the oldest settled drafts, and writes the file anew once most of it is history.
    fn compact(&mut self, lines: usize) -> io::Result<()> {
        let settled = |draft: &&Draft| draft.state.settled();
        let old = self
            .drafts
            .values()
            .filter(settled)
            .count()
            .saturating_sub(KEPT);
        let old: Vec<_> = self.drafts.values().filter(settled).take(old).collect();
        let old: Vec<_> = old.into_iter().map(|draft| draft.id.clone()).collect();
        for id in &old {
            self.drafts.remove(id);
        }
        if old.is_empty() && lines <= self.drafts.len() * 4 + 100 {
            return Ok(());
        }
        let mut text = Vec::new();
        for draft in self.drafts.values() {
            serde_json::to_writer(&mut text, draft)?;
            text.push(b'\n');
        }
        write_atomic(&self.path, &text)
    }

    fn write(&mut self, draft: Draft) -> io::Result<()> {
        append_line(&self.path, &serde_json::to_vec(&draft)?)?;
        self.drafts.insert(draft.id.clone(), draft);
        Ok(())
    }

    pub fn all(&self) -> impl DoubleEndedIterator<Item = &Draft> {
        self.drafts.values()
    }

    pub fn get(&self, id: &str) -> io::Result<&Draft> {
        self.drafts
            .get(id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no draft {id:?}")))
    }

    /// Records a draft, or returns the one with the same key, with `true`.
    pub fn create(&mut self, new: NewDraft, now: u64) -> io::Result<(Draft, bool)> {
        validate(&new)?;
        let same =
            |draft: &&Draft| new.key.is_some() && draft.key == new.key && draft.bot == new.bot;
        if let Some(known) = self.drafts.values().rfind(same) {
            return Ok((known.clone(), true));
        }
        let waiting = |draft: &&Draft| draft.state == DraftState::Pending && draft.bot == new.bot;
        let waiting = self.drafts.values().filter(waiting).count();
        if new.bot.is_some() && waiting >= MAX_PENDING {
            let error = format!(
                "{waiting} drafts already wait for the person; tell them, and draft no more until they looked"
            );
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, error));
        }
        let at = time::rfc3339(now);
        let draft = Draft {
            id: new_id('d', now),
            key: new.key,
            bot: new.bot,
            kind: new.kind,
            target: new.target,
            title: new.title,
            body: new.body,
            state: DraftState::Pending,
            warning: new.warning,
            outcome: None,
            turn: new.turn,
            told: false,
            connector: new.connector,
            created: at.clone(),
            updated: at.clone(),
        };
        self.write(draft.clone())?;
        show(&self.timeline, None, &draft, &at);
        Ok((draft, false))
    }

    pub fn change(
        &mut self,
        id: &str,
        now: u64,
        change: impl FnOnce(&mut Draft),
    ) -> io::Result<Draft> {
        let before = self.get(id)?.clone();
        let mut draft = before.clone();
        change(&mut draft);
        check_texts(&draft.target, &draft.title, &draft.body)?;
        draft.updated = time::rfc3339(now);
        self.write(draft.clone())?;
        show(&self.timeline, Some(&before), &draft, &draft.updated);
        Ok(draft)
    }

    /// How a send ended. Only a draft that is still on its way takes it:
    /// whatever else became of it meanwhile stays, and `false` says so.
    pub fn arrived(
        &mut self,
        id: &str,
        now: u64,
        state: DraftState,
        outcome: &str,
    ) -> io::Result<(Draft, bool)> {
        let known = self.get(id)?;
        if known.state != DraftState::Sending {
            return Ok((known.clone(), false));
        }
        let draft = self.change(id, now, |draft| {
            draft.state = state;
            draft.outcome = Some(outcome.to_owned());
        })?;
        Ok((draft, true))
    }

    /// A bot is gone, and a new one of that name is another.
    pub fn forget_bot(&mut self, bot: &str) -> io::Result<()> {
        let before = self.drafts.len();
        self.drafts
            .retain(|_, draft| draft.bot.as_deref() != Some(bot));
        if self.drafts.len() == before {
            return Ok(());
        }
        let mut text = Vec::new();
        for draft in self.drafts.values() {
            serde_json::to_writer(&mut text, draft)?;
            text.push(b'\n');
        }
        write_atomic(&self.path, &text)
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn validate(new: &NewDraft) -> io::Result<()> {
    let kind = &new.kind;
    let word = !kind.is_empty()
        && kind.len() <= 32
        && kind
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !word {
        return Err(invalid(
            "the kind of a draft is a word such as email, message or post",
        ));
    }
    if kind == CHANNEL {
        return Err(invalid(
            "a post to a channel is drafted with post_to_channel (channel send)",
        ));
    }
    check_texts(&new.target, &new.title, &new.body)
}

fn check_texts(target: &str, title: &str, body: &str) -> io::Result<()> {
    for (name, line) in [("target", target), ("title", title)] {
        if line.len() > MAX_LINE_BYTES || line.contains('\n') {
            let error =
                format!("the {name} of a draft is one line of at most {MAX_LINE_BYTES} bytes");
            return Err(invalid(error));
        }
    }
    if body.trim().is_empty() || body.len() > MAX_BODY_BYTES {
        let error = format!("the body of a draft has 1 to {MAX_BODY_BYTES} bytes");
        return Err(invalid(error));
    }
    Ok(())
}

/// A message in a channel's outbox, as the draft it is.
pub fn of_outgoing(out: &Outgoing) -> Draft {
    let state = match out.state {
        OutState::Waiting => DraftState::Pending,
        OutState::Queued | OutState::Sending => DraftState::Sending,
        OutState::Sent => DraftState::Sent,
        OutState::Failed => DraftState::Failed,
        OutState::Unsure => DraftState::Unsure,
        OutState::Rejected => DraftState::Discarded,
    };
    Draft {
        id: out.id.clone(),
        key: None,
        bot: out.bot.clone(),
        kind: CHANNEL.into(),
        target: out.link.clone(),
        title: String::new(),
        body: out.text.clone(),
        state,
        warning: out.reason.clone(),
        outcome: out.error.clone(),
        turn: None,
        told: out.told,
        connector: None,
        created: out.created_at.clone(),
        updated: out.updated_at.clone(),
    }
}

/// What a chat shows of a draft: the body of its entry.
pub fn entry_body(draft: &Draft) -> Map<String, Value> {
    let (text, cut) = clip(&draft.body, MAX_APPROVAL_BYTES);
    let body = json!({
        "draft_kind": draft.kind, "target": draft.target, "title": draft.title, "text": text,
        "state": draft.state, "warning": draft.warning, "outcome": draft.outcome,
    });
    let mut body = body.as_object().cloned().unwrap_or_default();
    if cut {
        body.insert("text_clipped".into(), json!(true));
    }
    // The app that sends it when the person does, and all that the app is
    // given beside the target, the title and the text: the card shows what
    // goes out, not a part of it.
    if let Some(link) = &draft.connector {
        body.insert("via".into(), json!(link.plugin));
        body.insert("with".into(), Value::Object(link.args.clone()));
    }
    body
}

/// Puts a bot's draft into its timeline, or what changed about it since
/// `before`. Not being able to costs the chat a line, never the draft.
pub fn show(timeline: &Timeline, before: Option<&Draft>, draft: &Draft, at: &str) {
    let Some(bot) = &draft.bot else { return };
    let conv = bot_conv(bot);
    let body = entry_body(draft);
    let done = match before {
        None => {
            let new = NewEntry {
                id: Some(draft.id.clone()),
                author: conv.clone(),
                kind: Kind::Draft,
                turn: draft.turn.clone(),
                reply_to: None,
                body: Value::Object(body),
            };
            timeline.append(&conv, new, at).map(drop)
        }
        Some(before) => {
            let was = entry_body(before);
            let changed: Map<String, Value> = body
                .into_iter()
                .filter(|(key, value)| was.get(key) != Some(value))
                .collect();
            if changed.is_empty() {
                return;
            }
            timeline.update(&conv, &draft.id, Value::Object(changed), at)
        }
    };
    if let Err(e) = done {
        eprintln!(
            "nightherd-botd: cannot show the draft {} in the timeline of {bot}: {e}",
            draft.id
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Events;

    fn drafts(dir: &std::path::Path) -> Drafts {
        let events = Arc::new(Events::new("run".into()));
        let timeline = Arc::new(Timeline::open(dir.join("timeline"), events));
        Drafts::open(dir.join("drafts.jsonl"), timeline).unwrap()
    }

    fn mail(bot: &str, body: &str) -> NewDraft {
        NewDraft {
            bot: Some(bot.into()),
            kind: "email".into(),
            target: "mina@example.com".into(),
            title: "Friday".into(),
            body: body.into(),
            ..NewDraft::default()
        }
    }

    #[test]
    fn a_draft_is_kept_changed_and_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let mut all = drafts(tmp.path());
        let (draft, duplicate) = all.create(mail("ada", "See you at ten."), 1_000).unwrap();
        assert!(!duplicate && draft.id.starts_with("d-"));
        assert_eq!(
            (draft.state, draft.outcome.as_ref()),
            (DraftState::Pending, None)
        );
        let changed = all
            .change(&draft.id, 2_000, |d| d.body = "See you at eleven.".into())
            .unwrap();
        assert_eq!(changed.created, draft.created);
        assert_ne!(changed.updated, draft.updated);
        all.change(&draft.id, 3_000, |d| {
            d.state = DraftState::Sent;
            d.outcome = Some("marked as sent".into());
        })
        .unwrap();
        drop(all);
        let all = drafts(tmp.path());
        let back = all.get(&draft.id).unwrap();
        assert_eq!(
            (back.state, back.body.as_str()),
            (DraftState::Sent, "See you at eleven.")
        );
        assert!(all.get("d-none").is_err());
        // As a chat has it: one entry, with what changed laid over it.
        let entries = all.timeline.entries("bot:ada").unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(
            (entry.id.as_str(), entry.kind, entry.author.as_str()),
            (draft.id.as_str(), Kind::Draft, "bot:ada")
        );
        assert_eq!(entry.body["state"], "sent");
        assert_eq!(entry.body["text"], "See you at eleven.");
        assert_eq!(entry.body["draft_kind"], "email");
        assert_eq!(entry.body["outcome"], "marked as sent");
    }

    #[test]
    fn the_card_has_all_that_goes_with_a_draft_and_loses_what_is_taken_out() {
        let tmp = tempfile::tempdir().unwrap();
        let mut all = drafts(tmp.path());
        let args = json!({"cc": ["lee@example.com"], "bcc": ["boss@example.com"], "replyToMessageId": "m-1"});
        let link = Link {
            plugin: "gmail".into(),
            tool: "send_message".into(),
            args: args.as_object().cloned().unwrap(),
        };
        let new = NewDraft {
            connector: Some(link),
            ..mail("ada", "See you at ten.")
        };
        let (draft, _) = all.create(new, 1_000).unwrap();
        let card = |all: &Drafts| all.timeline.entries("bot:ada").unwrap()[0].body.clone();
        assert_eq!((&card(&all)["via"], &card(&all)["with"]), (&json!("gmail"), &args));
        // Taken out of the draft, it is gone from the card too.
        all.change(&draft.id, 2_000, |draft| {
            let link = draft.connector.as_mut().unwrap();
            link.args.remove("bcc");
            link.args.remove("replyToMessageId");
        })
        .unwrap();
        assert_eq!(card(&all)["with"], json!({"cc": ["lee@example.com"]}));
        all.change(&draft.id, 3_000, |draft| draft.connector.as_mut().unwrap().args.clear()).unwrap();
        assert_eq!(card(&all)["with"], json!({}));
        // A draft that no app sends has neither.
        let (plain, _) = all.create(mail("bo", "text"), 4_000).unwrap();
        let body = entry_body(&plain);
        assert!(!body.contains_key("via") && !body.contains_key("with"));
    }

    #[test]
    fn how_a_send_ended_is_kept_only_while_the_draft_is_on_its_way() {
        let tmp = tempfile::tempdir().unwrap();
        let mut all = drafts(tmp.path());
        let (draft, _) = all.create(mail("ada", "text"), 1_000).unwrap();
        all.change(&draft.id, 2_000, |draft| draft.state = DraftState::Sending).unwrap();
        let (sent, applied) = all.arrived(&draft.id, 3_000, DraftState::Sent, "sent with Gmail").unwrap();
        assert!(applied);
        assert_eq!((sent.state, sent.outcome.as_deref()), (DraftState::Sent, Some("sent with Gmail")));
        // Not on its way: what it is stays, whatever the send says.
        let (other, _) = all.create(mail("ada", "more"), 4_000).unwrap();
        all.change(&other.id, 5_000, |draft| {
            draft.state = DraftState::Discarded;
            draft.outcome = Some("discarded by the person".into());
        })
        .unwrap();
        let (kept, applied) = all.arrived(&other.id, 6_000, DraftState::Failed, "not sent").unwrap();
        assert!(!applied);
        assert_eq!((kept.state, kept.outcome.as_deref()), (DraftState::Discarded, Some("discarded by the person")));
        assert_eq!(all.get(&other.id).unwrap().updated, time::rfc3339(5_000));
        assert!(all.arrived("d-none", 7_000, DraftState::Sent, "x").is_err());
    }

    #[test]
    fn the_same_key_is_one_draft_and_too_many_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let mut all = drafts(tmp.path());
        let keyed = |key: &str| NewDraft {
            key: Some(key.into()),
            ..mail("ada", "text")
        };
        let (first, _) = all.create(keyed("k"), 1).unwrap();
        let (again, duplicate) = all.create(keyed("k"), 2).unwrap();
        assert!(duplicate && again.id == first.id);
        for n in 1..MAX_PENDING {
            all.create(mail("ada", &format!("text {n}")), 10 + n as u64)
                .unwrap();
        }
        let error = all.create(mail("ada", "one more"), 100).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ResourceBusy);
        // Another bot's do not count, and neither do settled ones.
        all.create(mail("bo", "text"), 101).unwrap();
        all.change(&first.id, 102, |d| d.state = DraftState::Discarded)
            .unwrap();
        all.create(mail("ada", "one more"), 103).unwrap();
        all.forget_bot("ada").unwrap();
        assert_eq!(all.all().count(), 1);
        drop(all);
        assert_eq!(drafts(tmp.path()).all().count(), 1);
    }

    #[test]
    fn what_is_no_draft_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut all = drafts(tmp.path());
        let bad = [
            NewDraft {
                kind: "E mail".into(),
                ..mail("ada", "text")
            },
            NewDraft {
                kind: CHANNEL.into(),
                ..mail("ada", "text")
            },
            NewDraft {
                title: "two\nlines".into(),
                ..mail("ada", "text")
            },
            NewDraft {
                target: "x".repeat(MAX_LINE_BYTES + 1),
                ..mail("ada", "text")
            },
            mail("ada", "  "),
            mail("ada", &"x".repeat(MAX_BODY_BYTES + 1)),
        ];
        for new in bad {
            assert_eq!(
                all.create(new, 1).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let (draft, _) = all.create(mail("ada", "text"), 1).unwrap();
        assert!(all.change(&draft.id, 2, |d| d.body.clear()).is_err());
        assert_eq!(all.get(&draft.id).unwrap().body, "text");
    }
}
