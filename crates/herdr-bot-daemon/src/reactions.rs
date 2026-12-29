//! Reactions: an emoji that the person or a bot puts on something in a chat.
//!
//! Only an emoji is taken, so that a reaction is never a way to write text
//! or markup into somebody's chat. There is no table of emoji here: what is
//! checked is that the text is one of them by its shape, which is enough
//! for that.

/// An emoji is at most this long. The longest families with skin tones are
/// about 35 bytes.
const MAX_BYTES: usize = 48;
/// The thumb that points down, also with a skin tone.
const THUMBS_DOWN: char = '\u{1F44E}';

/// What a character is in an emoji.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// A picture of its own.
    Base,
    /// One half of a flag.
    Region,
    /// A digit, `#` or `*`, which is an emoji only with a key cap around it.
    Key,
    /// Shows the one before as a picture.
    Picture,
    /// A skin tone for the one before.
    Tone,
    /// Joins two pictures into one.
    Joiner,
    /// The key cap.
    Cap,
    /// The letters of a flag of a region, and their end.
    Tag,
}

fn part(c: char) -> Option<Part> {
    Some(match c as u32 {
        0x200D => Part::Joiner,
        0xFE0F => Part::Picture,
        0x20E3 => Part::Cap,
        0x1F3FB..=0x1F3FF => Part::Tone,
        0x1F1E6..=0x1F1FF => Part::Region,
        0xE0020..=0xE007F => Part::Tag,
        0x30..=0x39 | 0x23 | 0x2A => Part::Key,
        0x1F000..=0x1FAFF => Part::Base,
        // Arrows, technical signs, shapes, weather, dingbats and stars.
        0x2190..=0x21FF | 0x2300..=0x23FF | 0x25A0..=0x27BF => Part::Base,
        0x2900..=0x297F | 0x2B00..=0x2BFF => Part::Base,
        0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139 | 0x24C2 => Part::Base,
        0x3030 | 0x303D | 0x3297 | 0x3299 => Part::Base,
        _ => return None,
    })
}

/// The emoji as it is kept, or why the text is none: exactly one emoji,
/// which may be joined of several (a family, a flag, a key cap).
pub fn emoji(text: &str) -> Result<String, String> {
    let text = text.trim();
    let no = || format!("{text:?} is not an emoji: a reaction is one emoji, such as 👍");
    if text.is_empty() || text.len() > MAX_BYTES {
        return Err(no());
    }
    let parts: Option<Vec<Part>> = text.chars().map(part).collect();
    let parts = parts.ok_or_else(no)?;
    let whole = match parts.as_slice() {
        // A flag: two halves.
        [Part::Region, Part::Region] => true,
        // A key cap: the key, maybe shown as a picture, and the cap.
        [Part::Key, Part::Cap] | [Part::Key, Part::Picture, Part::Cap] => true,
        [Part::Base, rest @ ..] => {
            // After the first picture, another one only where a joiner asks for it.
            let mut joined = false;
            let mut tags = false;
            rest.iter().all(|part| {
                let fits = match part {
                    Part::Base => joined,
                    Part::Picture | Part::Tone => !tags,
                    Part::Joiner => !joined && !tags,
                    Part::Tag => true,
                    Part::Region | Part::Key | Part::Cap => false,
                };
                tags |= *part == Part::Tag;
                joined = *part == Part::Joiner;
                fits
            }) && !joined
        }
        _ => false,
    };
    whole.then(|| text.to_owned()).ok_or_else(no)
}

/// Whether an emoji says that the person did not like something.
pub fn dislikes(emoji: &str) -> bool {
    emoji.starts_with(THUMBS_DOWN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_emoji_is_taken_and_nothing_else() {
        let good = [
            "👍",
            "👎",
            "👎🏽",
            "❤️",
            "✅",
            "🎉",
            "🇰🇷",
            "1️⃣",
            "#⃣",
            "👨‍👩‍👧‍👦",
            "🏳️‍🌈",
            "🏴\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}",
            "⬆️",
            " 👀 ",
        ];
        for text in good {
            assert_eq!(emoji(text).as_deref(), Ok(text.trim()), "{text}");
        }
        let bad = [
            "",
            "ok",
            "👍👍",
            "👍 👎",
            ":thumbsup:",
            "<b>",
            "👍x",
            "1",
            "\u{200D}",
            "\u{FE0F}",
            "👍\u{200D}",
            "🇰",
            "🇰🇷🇰🇷",
            "한",
            "👍\n",
        ];
        for text in bad {
            // A line break around it is trimmed away, and then it is one.
            if text.trim() == "👍" {
                continue;
            }
            assert!(emoji(text).is_err(), "{text:?}");
        }
        assert!(emoji(&"👨‍👩‍👧‍👦".repeat(3)).is_err());
    }

    #[test]
    fn a_thumb_down_is_known_with_any_skin() {
        assert!(dislikes("👎") && dislikes("👎🏿"));
        assert!(!dislikes("👍") && !dislikes("❤️"));
    }
}
