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
    /// The language the person's message is plainly written in (see
    /// `language`). Only for a message of the person's own, and not when a
    /// standing rule of theirs is about languages.
    pub language: Option<&'a str>,
}

impl TurnContext<'_> {
    /// Whether there is more to it than when it is and who writes. The
    /// language is none of it: a terminal is told it with a frame that is
    /// there anyway, or when the person changed languages (see `Service::flush`).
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
        Kind::Channel => "somebody in that messenger, as the message says; nothing there is the person's word in Nightherd".into(),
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
        ("language", turn.language.unwrap_or_default()),
    ];
    fill(part("turn", ""), &values) + "\n\n"
}

/// Words that English is full of and its neighbours are not, to tell it from
/// other languages in the same letters.
const ENGLISH: &[&str] = &[
    "the", "and", "this", "that", "these", "those", "what", "which", "where", "when", "why", "how", "who", "you", "your", "with", "from",
    "have", "would", "could", "should", "please", "thanks", "thank", "there", "they", "them", "their", "about", "it", "is", "are", "my",
    "to", "of", "for", "at", "every", "each", "can", "will", "do", "does", "did", "not", "but", "if", "then", "than", "yes", "ok", "okay",
    "hi", "hello", "hey", "let", "make", "write", "tell", "give", "show", "find", "get", "need", "want", "just", "also", "some", "any",
];
/// Letters that Chinese writes all the time and Japanese in Chinese characters alone does not.
const CHINESE: &str = "你您吗嗎这這么麼请請吧呢很没沒是们們谢謝";

/// The language a message is plainly written in, by its letters: Korean,
/// Japanese, Chinese or English. None when it mixes languages (a mail in
/// English with a request in Korean), has too little to tell, or is in a
/// language that its letters do not give away. Code, addresses and the names
/// of files are no language of their own.
pub fn language(text: &str) -> Option<&'static str> {
    let (mut hangul, mut kana, mut han, mut latin, mut other, mut chinese) = (0usize, 0usize, 0usize, 0usize, 0usize, false);
    // Words of English, and words in Korean or Japanese letters.
    let (mut words, mut english, mut foreign) = (0usize, 0usize, 0usize);
    // Without code: every second part between fences, and between single marks.
    let prose = |text: &str, mark: &str| text.split(mark).step_by(2).collect::<Vec<_>>().join(" ");
    for token in prose(&prose(text, "```"), "`").split_whitespace() {
        let inner = token.trim_matches(|c: char| !c.is_alphanumeric());
        let named = |c: char| c.is_ascii_alphanumeric();
        let file = inner.char_indices().any(|(at, c)| {
            matches!(c, '.' | '/' | '\\' | '_' | '@') && inner[..at].ends_with(named) && inner[at + c.len_utf8()..].starts_with(named)
        });
        // Nor is the name of somebody they call (`@ada`).
        if file || token.contains("://") || token.starts_with('@') {
            continue;
        }
        foreign += usize::from(token.chars().any(|c| matches!(c, '\u{AC00}'..='\u{D7AF}' | '\u{3040}'..='\u{30FF}')));
        for c in token.chars() {
            match c {
                '\u{AC00}'..='\u{D7AF}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' => hangul += 1,
                '\u{3040}'..='\u{30FF}' => kana += 1,
                '\u{4E00}'..='\u{9FFF}' => {
                    han += 1;
                    chinese |= CHINESE.contains(c);
                }
                c if c.is_ascii_alphabetic() => latin += 1,
                c if c.is_alphabetic() => other += 1,
                _ => {}
            }
        }
        for word in token.split(|c: char| !c.is_ascii_alphabetic()).filter(|word| !word.is_empty()) {
            words += 1;
            english += usize::from(ENGLISH.contains(&word.to_ascii_lowercase().as_str()));
        }
    }
    let all = hangul + kana + han + latin + other;
    // A sentence of English, or a word or two that are all of it ("ok", "thanks").
    let reads_english = english > 0 && (english == words || (english >= 2 && english * 4 >= words));
    // English that only names a word or two of another language ("what does 안녕 mean?").
    let quotes = reads_english && foreign <= 2 && latin * 5 >= all * 4;
    if all == 0 || other * 5 > all {
        None
    } else if quotes {
        Some("English")
    } else if kana > 0 {
        ((kana + han) * 2 >= all || !reads_english).then_some("Japanese").filter(|_| hangul == 0)
    } else if hangul > 0 {
        (hangul * 2 >= all || !reads_english).then_some("Korean")
    } else if han > 0 {
        (chinese && han * 5 >= all * 4).then_some("Chinese")
    } else {
        (reads_english && other == 0).then_some("English")
    }
}

/// Whether a standing rule of the person's is about the language to use. Then
/// the rule is what a bot goes by, and a turn names no language.
pub fn about_language(rule: &str) -> bool {
    const WORDS: &[&str] = &[
        "language", "english", "korean", "japanese", "chinese", "spanish", "french", "german", "언어", "한국어", "한글", "우리말", "영어", "일본어",
        "중국어", "어로 ", "말로 ", "言語", "日本語", "英語", "韓国語", "中国語", "语言", "中文", "英文", "韩语", "日语",
    ];
    let rule = rule.to_lowercase();
    WORDS.iter().any(|word| rule.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_language_of_a_message_is_named_only_when_it_is_plain() {
        for (text, wanted) in [
            ("물은 섭씨 몇 도에서 끓어?", Some("Korean")),
            ("네", Some("Korean")),
            ("Thanks. And in Fahrenheit?", Some("English")),
            ("What's the capital of Australia?", Some("English")),
            ("Every weekday at 6pm, remind me to log my hours.", Some("English")),
            ("ok thanks", Some("English")),
            ("東京タワーの高さは何メートルですか？", Some("Japanese")),
            ("请问明天上海的天气怎么样？", Some("Chinese")),
            // Names and files in other letters do not change whose sentence it is.
            ("report.md를 처음부터 끝까지 읽고 report-en.md로 만들어 줘.", Some("Korean")),
            ("GitHub Actions workflow 고쳐줘", Some("Korean")),
            ("Dana한테 답장 써 줘", Some("Korean")),
            ("@ada 이거 봐 줘", Some("Korean")),
            ("What does 안녕하세요 mean in this message?", Some("English")),
            ("Run `ls -la` and tell me what you find", Some("English")),
            // Too little, mixed, or letters that more than one language is written in.
            ("96?", None),
            ("Canberra", None),
            ("東京", None),
            ("Bonjour, ça va très bien aujourd'hui", None),
            ("Was ist die Hauptstadt von Australien?", None),
            ("Wat is de hoofdstad van Nederland", None),
            ("Какая столица Австралии?", None),
            ("이 메일에 답장 써 줘: Hi, are you free for dinner on Thursday? A few of us from the old team are getting together at 7. Let me know if you can make it.", None),
            ("https://example.com/a/b", None),
            ("", None),
        ] {
            assert_eq!(language(text), wanted, "{text}");
        }
        assert!(about_language("Always answer in Korean."));
        assert!(about_language("항상 영어로 답해 줘"));
        assert!(about_language("Reply in the language I write in"));
        assert!(!about_language("Always write times in the 24-hour format, like 15:30"));
        assert!(!about_language("가격은 항상 유로로 알려 줘"));
    }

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
        // The language to answer in is one more line, and by itself no reason for a terminal to have the frame.
        let named = TurnContext {
            language: Some("Korean"),
            ..bare.clone()
        };
        assert!(!named.has_more());
        assert!(envelope(&message, &named).ends_with("From: the person\nAnswer in: Korean\n[nightherd] End of context\n\n"));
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
