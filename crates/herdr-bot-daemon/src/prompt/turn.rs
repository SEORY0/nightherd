//! What a turn is told beside its message: when it is, where and who
//! writes, and what came with it. It stands in a frame of its own before
//! the message, so that it is not taken for the words of whoever wrote.
//!
//! A session gets it with every message. A terminal, where the person may
//! read along and every line is typed, gets it when there is more to say
//! than the time and the sender.

use super::template::{fill, part};
use crate::mentions::USER;
use crate::store::{Kind, Message};

/// What there is to tell of one turn. A line with nothing in it is left out.
#[derive(Clone, Debug, Default)]
pub struct TurnContext<'a> {
    /// The local time, with its zone.
    pub time: &'a str,
    /// The files that came with the message, and where the bot reads them.
    pub attachments: Option<&'a str>,
    /// What still waits for the person from this bot.
    pub open: Option<&'a str>,
    /// Facts of memory that fit the message: background, as all memory is.
    pub memory: Option<&'a str>,
    /// Skills that may fit the message, for a bot that has too many to be
    /// told what each is for (see `prompt::fitting_skills`).
    pub skills: Option<&'a str>,
    /// What happened to earlier messages while the bot was not at a turn.
    pub since: Option<&'a str>,
}

impl TurnContext<'_> {
    /// Whether there is more to it than when it is and who writes.
    pub fn has_more(&self) -> bool {
        [self.attachments, self.open, self.memory, self.skills, self.since]
            .iter()
            .any(Option::is_some)
    }
}

/// Where a message is said, in the words of the frame; nothing for what the
/// daemon itself tells a bot.
pub fn chat(message: &Message) -> &'static str {
    match message.kind {
        Kind::Message | Kind::Choice => "one to one with the person, in Nightherd",
        Kind::Dm | Kind::Question | Kind::Answer => {
            "between you and another assistant; the person does not read along"
        }
        Kind::Room => "a room with other assistants",
        Kind::Channel => "a messenger outside Nightherd",
        Kind::Task | Kind::Routine | Kind::Reflection | Kind::Reply | Kind::Notice | Kind::Tool => {
            ""
        }
    }
}

/// Who writes.
pub fn from(message: &Message) -> String {
    match message.kind {
        Kind::Message => "the person".to_owned(),
        Kind::Dm | Kind::Question => format!("the assistant {}", message.from),
        Kind::Answer => format!("the assistant {}, answering you", message.from),
        Kind::Room if message.from == USER => "the person, in the room".into(),
        Kind::Room => "another member of the room, not the person".into(),
        Kind::Task => "a background job of yours".into(),
        Kind::Routine => "a routine of yours".into(),
        Kind::Channel => "a guest, not the person".into(),
        Kind::Choice => "the person, picking an answer".into(),
        Kind::Reflection | Kind::Reply | Kind::Notice | Kind::Tool => "Nightherd".into(),
    }
}

/// The frame for `message`, with the empty line that parts it from the message.
pub fn envelope(message: &Message, turn: &TurnContext) -> String {
    let from = from(message);
    let values = [
        ("time", turn.time),
        ("chat", chat(message)),
        ("from", from.as_str()),
        ("attachments", turn.attachments.unwrap_or_default()),
        ("open", turn.open.unwrap_or_default()),
        ("memory", turn.memory.unwrap_or_default()),
        ("skills", turn.skills.unwrap_or_default()),
        ("since", turn.since.unwrap_or_default()),
    ];
    fill(part("turn", ""), &values) + "\n\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frame_has_only_the_lines_that_say_something() {
        let message: Message = serde_json::from_value(serde_json::json!({
            "message_id": "m-1", "bot": "ada", "kind": "message", "from": "user", "text": "hi", "state": "queued", "attempts": 0,
            "created_at": "2026-12-22T00:00:00.000Z", "updated_at": "2026-12-22T00:00:00.000Z",
        }))
        .unwrap();
        let bare = TurnContext {
            time: "2026-12-22 09:00 (Asia/Seoul)",
            ..TurnContext::default()
        };
        assert!(!bare.has_more());
        assert_eq!(
            envelope(&message, &bare),
            "[nightherd] Context for this turn\nTime: 2026-12-22 09:00 (Asia/Seoul)\nChat: one to one with the person, in Nightherd\n\
             From: the person\n[nightherd] End of context\n\n"
        );
        let full = TurnContext {
            attachments: Some("a.png at /x/a.png"),
            open: Some("1 question"),
            memory: Some("[f-1] Likes tea."),
            skills: Some("brew: Make tea the way they like it."),
            since: Some("an edit"),
            ..bare
        };
        assert!(full.has_more());
        assert_eq!(
            envelope(&message, &full),
            "[nightherd] Context for this turn\nTime: 2026-12-22 09:00 (Asia/Seoul)\nChat: one to one with the person, in Nightherd\n\
             From: the person\nAttachments: a.png at /x/a.png\nStill open: 1 question\nPossibly relevant memory: [f-1] Likes tea.\n\
             Skills that may fit: brew: Make tea the way they like it.\nSince last turn: an edit\n[nightherd] End of context\n\n"
        );
    }
}
