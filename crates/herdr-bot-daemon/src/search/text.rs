//! The words of a text, as the index keeps them and as a query asks for them.
//!
//! Korean puts particles on its words and does not always put spaces between
//! them, so a run of Hangul is kept three ways: as it stands, without a
//! common particle or ending at its end ("민지는" is also "민지"), and as every
//! pair of neighbouring syllables ("~민지", "~지는"). English words, numbers
//! and ids are kept whole: `PAY-2291` is one word, and `pay` and `2291` too.
//!
//! A query is read the same way. What stands between quotes is a phrase to
//! find word for word, and what looks like an id is one. So that a question
//! in other words still finds something without a model, a short list of
//! common Korean paraphrases adds the words that mean the same ("돌려받" also
//! asks for "환불").

use std::collections::{HashMap, HashSet};

/// What marks a pair of syllables among the terms.
pub const GRAM: char = '~';

/// How much a term of a query counts.
const WORD: f32 = 1.0;
const ID: f32 = 2.0;
const PAIR: f32 = 0.35;
const SYNONYM: f32 = 0.6;
const SYNONYM_PAIR: f32 = 0.2;

/// What a Hangul word may end with and still be the same word. The longest
/// that fits is taken off, once.
const ENDINGS: [&str; 96] = [
    "했습니다",
    "에서는",
    "에게서",
    "으로는",
    "으로도",
    "으로서",
    "으로써",
    "이라고",
    "이라는",
    "까지는",
    "부터는",
    "에서도",
    "에게는",
    "한테는",
    "이라도",
    "이지만",
    "합니다",
    "습니다",
    "입니다",
    "됩니다",
    "했어요",
    "이에요",
    "에서",
    "에게",
    "한테",
    "으로",
    "부터",
    "까지",
    "처럼",
    "보다",
    "마다",
    "조차",
    "마저",
    "밖에",
    "이나",
    "이랑",
    "이라",
    "이며",
    "이고",
    "이다",
    "이야",
    "라고",
    "라는",
    "하고",
    "에는",
    "에도",
    "와는",
    "과는",
    "께서",
    "해요",
    "했다",
    "한다",
    "하다",
    "하는",
    "해서",
    "하기",
    "하게",
    "했지",
    "했어",
    "하면",
    "된다",
    "되는",
    "예요",
    "어요",
    "아요",
    "네요",
    "군요",
    "지요",
    "은",
    "는",
    "이",
    "가",
    "을",
    "를",
    "의",
    "에",
    "도",
    "만",
    "와",
    "과",
    "로",
    "랑",
    "나",
    "야",
    "고",
    "며",
    "죠",
    "요",
    "께",
    "서",
    "들",
    "님",
    "씨",
    "엔",
    "한",
    "할",
];

/// Words that mean about the same. A query with one of them also asks for
/// the others, for less. Hangul is found anywhere in the query, so that an
/// ending does not hide it; anything else as a whole word.
const SAME: [&[&str]; 40] = [
    &["환불", "반품", "돌려받", "돌려주", "리펀드", "refund"],
    &["회의", "미팅", "meeting", "모임"],
    &["일정", "스케줄", "schedule", "캘린더", "calendar"],
    &["좋아", "선호", "즐겨", "prefer", "favorite", "likes"],
    &["싫어", "꺼려", "기피", "dislike", "avoid"],
    &["메일", "이메일", "email", "mail"],
    &["연락", "contact", "소통"],
    &[
        "출시",
        "런칭",
        "론칭",
        "launch",
        "릴리스",
        "release",
        "배포",
    ],
    &["마감", "기한", "데드라인", "deadline"],
    &["담당", "책임자", "owner", "맡고", "맡은"],
    &["회사", "직장", "company"],
    &["팀장", "리더", "lead", "매니저", "manager"],
    &["버그", "오류", "에러", "error", "bug", "장애"],
    &["고객", "손님", "customer", "클라이언트", "client", "거래처"],
    &["가격", "비용", "요금", "price", "cost", "금액"],
    &["결제", "지불", "payment"],
    &["커피", "coffee"],
    &["아침", "오전", "morning"],
    &["저녁", "evening", "night"],
    &["점심", "lunch"],
    &["휴가", "연차", "vacation", "휴무"],
    &["프로젝트", "project", "과제"],
    &["문서", "도큐먼트", "document", "자료"],
    &["코드", "소스", "code"],
    &["테스트", "시험", "test", "검증"],
    &["검토", "리뷰", "review"],
    &["보고", "리포트", "report"],
    &["언제", "날짜", "when"],
    &["어디", "장소", "where", "위치"],
    &["이름", "name", "호칭"],
    &["직업", "직무", "역할", "role", "job"],
    &["도구", "tool", "프로그램"],
    &["언어", "language"],
    &["여행", "출장", "trip", "travel"],
    &["생일", "birthday"],
    &["가족", "family"],
    &["강아지", "반려견", "dog"],
    &["고양이", "반려묘", "cat"],
    &["수정", "변경", "고치", "change", "fix"],
    &["삭제", "지우", "delete", "remove"],
];

/// Words that say nothing about what a text is about: not counted when it
/// is asked whether a fact fits a message well.
const EMPTY: [&str; 74] = [
    "the",
    "a",
    "an",
    "is",
    "are",
    "was",
    "were",
    "be",
    "to",
    "of",
    "in",
    "on",
    "at",
    "and",
    "or",
    "for",
    "it",
    "this",
    "that",
    "with",
    "i",
    "you",
    "my",
    "me",
    "we",
    "our",
    "your",
    "do",
    "does",
    "did",
    "what",
    "how",
    "when",
    "where",
    "who",
    "why",
    "can",
    "could",
    "would",
    "should",
    "will",
    "please",
    "have",
    "has",
    "not",
    "no",
    "yes",
    "so",
    "if",
    "but",
    "as",
    "by",
    "from",
    "about",
    "그리고",
    "그래서",
    "하지만",
    "그런데",
    "오늘",
    "지금",
    "이거",
    "그거",
    "저거",
    "이것",
    "그것",
    "우리",
    "제가",
    "저는",
    "나는",
    "내가",
    "어떻게",
    "무엇",
    "뭐",
    "좀",
];

fn hangul(c: char) -> bool {
    ('\u{AC00}'..='\u{D7A3}').contains(&c)
}

/// What holds the parts of an id together: `PAY-2291`, `v1.2`, `a_b`, `src/x`.
fn joins(c: char) -> bool {
    matches!(c, '-' | '_' | '.' | '/' | ':' | '#' | '@')
}

/// A text in small letters with single spaces: what a phrase is looked for in.
pub fn normalized(text: &str) -> String {
    let lower = text.to_lowercase();
    lower.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A Hangul word without a common particle or ending. None when nothing
/// comes off, or too little would be left.
fn stem(word: &str) -> Option<&str> {
    let length = word.chars().count();
    ENDINGS.iter().find_map(|ending| {
        let stem = word.strip_suffix(ending)?;
        let left = stem.chars().count();
        // One syllable is a word only of a short one: "팀의" is "팀".
        (left >= 2 || (left == 1 && length == 2)).then_some(stem)
    })
}

/// One run of letters of one kind, as the words and pairs it is kept by.
fn run(word: &str, korean: bool, words: &mut Vec<String>, pairs: &mut Vec<String>) {
    if !korean {
        let word = word.trim_matches(joins);
        if word.is_empty() {
            return;
        }
        words.push(word.to_owned());
        if word.contains(joins) {
            let parts = word.split(joins).filter(|part| !part.is_empty());
            words.extend(parts.map(str::to_owned));
        }
        return;
    }
    words.push(word.to_owned());
    if let Some(stem) = stem(word) {
        words.push(stem.to_owned());
    }
    let letters: Vec<char> = word.chars().collect();
    for pair in letters.windows(2) {
        pairs.push(format!("{GRAM}{}{}", pair[0], pair[1]));
    }
}

/// The words of a text and the pairs of its Hangul, in the order they stand.
fn split(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut words, mut pairs) = (Vec::new(), Vec::new());
    let lower = text.to_lowercase();
    let mut current = String::new();
    let mut korean = false;
    for c in lower.chars().chain([' ']) {
        let letter = c.is_alphanumeric() || (joins(c) && !current.is_empty() && !korean);
        if letter && (current.is_empty() || hangul(c) == korean) {
            korean = hangul(c);
            current.push(c);
            continue;
        }
        if !current.is_empty() {
            run(&current, korean, &mut words, &mut pairs);
            current.clear();
        }
        if c.is_alphanumeric() {
            korean = hangul(c);
            current.push(c);
        }
    }
    (words, pairs)
}

/// Every term of a text, as often as it stands there.
pub fn terms(text: &str) -> Vec<String> {
    let (mut words, pairs) = split(text);
    words.extend(pairs);
    words
}

/// Whether a word reads like an id, a number or a code: found word for word.
fn id_like(word: &str) -> bool {
    let digits = word.chars().filter(char::is_ascii_digit).count();
    let letters = word.chars().any(|c| c.is_alphabetic());
    let joined = word.contains(joins);
    let length = word.chars().count();
    !word.chars().any(hangul)
        && digits > 0
        && length >= 2
        && (letters || joined || (digits == length && length >= 3))
}

/// A query, read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    /// What stood between quotes, normalized.
    pub phrases: Vec<String>,
    /// What looks like an id.
    pub ids: Vec<String>,
    /// The terms to look for, each with how much it counts.
    pub terms: Vec<(String, f32)>,
    /// All of it, normalized, without the quotes.
    pub plain: String,
}

impl Query {
    /// Whether it asks for something word for word.
    pub fn exact(&self) -> bool {
        !self.phrases.is_empty() || !self.ids.is_empty()
    }
}

/// Takes the phrases between quotes out of a query: straight or curly.
fn quoted(text: &str) -> (Vec<String>, String) {
    let (mut phrases, mut rest) = (Vec::new(), String::new());
    let mut open: Option<String> = None;
    for c in text.chars() {
        let quote = matches!(c, '"' | '\u{201C}' | '\u{201D}' | '\u{300C}' | '\u{300D}');
        match (&mut open, quote) {
            (None, true) => open = Some(String::new()),
            (Some(phrase), true) => {
                let phrase = normalized(phrase);
                if !phrase.is_empty() {
                    rest.push_str(&format!(" {phrase} "));
                    phrases.push(phrase);
                }
                open = None;
            }
            (Some(phrase), false) => phrase.push(c),
            (None, false) => rest.push(c),
        }
    }
    // A quote that was never closed is a mark like any other.
    if let Some(phrase) = open {
        rest.push_str(&phrase);
    }
    (phrases, rest)
}

/// The other words of every group that the query has a word of.
fn same(plain: &str, words: &HashSet<&str>) -> Vec<&'static str> {
    let has = |member: &&str| match member.chars().any(hangul) {
        true => plain.contains(*member),
        false => words.contains(*member),
    };
    let groups = SAME.iter().filter(|group| group.iter().any(&has));
    let others = groups.flat_map(|group| group.iter().filter(|m| !has(m)));
    others.copied().collect()
}

/// Reads a query. With `expand`, words that mean the same are asked for too.
pub fn query(text: &str, expand: bool) -> Query {
    let (phrases, rest) = quoted(text);
    let plain = normalized(&rest);
    let (words, pairs) = split(&plain);
    let mut weights: HashMap<String, f32> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut add = |term: String, weight: f32| match weights.get_mut(&term) {
        Some(known) => *known = known.max(weight),
        None => {
            weights.insert(term.clone(), weight);
            order.push(term);
        }
    };
    let mut ids = Vec::new();
    for word in &words {
        let id = id_like(word);
        if id && !ids.contains(word) {
            ids.push(word.clone());
        }
        add(word.clone(), if id { ID } else { WORD });
    }
    for pair in pairs {
        add(pair, PAIR);
    }
    // A part of an id is not an id of its own: `2291` of `PAY-2291`.
    let whole = ids.clone();
    ids.retain(|id| {
        !whole
            .iter()
            .any(|other| other != id && other.split(joins).any(|part| part == id))
    });
    if expand {
        let known: HashSet<&str> = words.iter().map(String::as_str).collect();
        for other in same(&plain, &known) {
            let (words, pairs) = split(other);
            words.into_iter().for_each(|word| add(word, SYNONYM));
            pairs.into_iter().for_each(|pair| add(pair, SYNONYM_PAIR));
        }
    }
    let terms = order
        .into_iter()
        .map(|term| {
            let weight = weights[&term];
            (term, weight)
        })
        .collect();
    Query {
        phrases,
        ids,
        terms,
        plain,
    }
}

/// Whether a term of a query says what a text is about: a whole word that is
/// not one of the empty ones.
pub fn telling(term: &str) -> bool {
    !term.starts_with(GRAM) && term.chars().count() >= 2 && !EMPTY.contains(&term)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(terms: &[String], term: &str) -> bool {
        terms.iter().any(|known| known == term)
    }

    #[test]
    fn hangul_is_kept_whole_without_its_particle_and_in_pairs() {
        let terms = terms("민지는 결제 팀 PM이고 메신저보다 메일을 선호한다.");
        for term in [
            "민지는",
            "민지",
            "~민지",
            "~지는",
            "결제",
            "팀",
            "pm",
            "메신저보다",
            "메신저",
            "메일",
            "선호한다",
            "선호",
            "~선호",
        ] {
            assert!(has(&terms, term), "{term}: {terms:?}");
        }
        // A short word keeps its one syllable; a longer one is not cut to one.
        assert!(has(&super::terms("팀의 목표"), "팀"));
        assert_eq!(stem("가는"), Some("가"));
        assert_eq!(stem("민지에게서"), Some("민지"));
        assert_eq!(stem("회의실"), None);
        assert_eq!(stem("회의록은"), Some("회의록"));
    }

    #[test]
    fn english_and_ids_stay_whole() {
        let terms = terms("Ticket PAY-2291 failed with ERR_5031 in v1.2 (see src/pay.rs).");
        for term in [
            "ticket",
            "pay-2291",
            "pay",
            "2291",
            "err_5031",
            "v1.2",
            "src/pay.rs",
            "failed",
        ] {
            assert!(has(&terms, term), "{term}: {terms:?}");
        }
        assert!(!terms.iter().any(|term| term.starts_with(GRAM)));
        // Next to Hangul an id is its own word.
        assert!(has(&super::terms("f-31을 고쳐줘"), "f-31"));
        for (word, id) in [
            ("pay-2291", true),
            ("f-3", true),
            ("5031", true),
            ("42", false),
            ("v2", true),
            ("launch", false),
            ("민지", false),
        ] {
            assert_eq!(id_like(word), id, "{word}");
        }
    }

    #[test]
    fn a_query_has_phrases_ids_and_words_that_mean_the_same() {
        let asked = query("\"다음 주  화요일\" PAY-2291 환불", true);
        assert_eq!(asked.phrases, ["다음 주 화요일"]);
        assert_eq!(asked.ids, ["pay-2291"]);
        assert!(asked.exact());
        let weight = |term: &str| asked.terms.iter().find(|(t, _)| t == term).map(|(_, w)| *w);
        assert_eq!(weight("pay-2291"), Some(ID));
        assert_eq!(weight("환불"), Some(WORD));
        assert_eq!(weight("refund"), Some(SYNONYM));
        assert_eq!(weight("반품"), Some(SYNONYM));
        assert_eq!(weight("~화요"), Some(PAIR));
        // In other words, with an ending on it.
        let reworded = query("돈 돌려받는 건 언제였지", true);
        let weight = |term: &str| reworded.terms.iter().any(|(t, _)| t == term);
        assert!(weight("환불") && !reworded.exact());
        assert!(
            !query("돈 돌려받는 건", false)
                .terms
                .iter()
                .any(|(t, _)| t == "환불")
        );
        // An English word only as a whole.
        assert!(
            !query("prefers", true)
                .terms
                .iter()
                .any(|(t, _)| t == "선호")
        );
        assert!(
            query("what does she prefer", true)
                .terms
                .iter()
                .any(|(t, _)| t == "선호")
        );
        assert_eq!(query("\"open", true).plain, "open");
        assert!(telling("launch") && !telling("the") && !telling("~민지") && !telling("오늘"));
    }
}
