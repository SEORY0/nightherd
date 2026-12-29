//! The texts of `prompts/*.md`, which the build embeds, and how they are
//! filled in.
//!
//! A file is its main text and, after lines like `<!-- name -->`, shorter
//! texts that belong to it: the variants of a sentence, a note for when
//! something was cut. `{{key}}` stands for a value. A line whose values are
//! all empty is left out, so a template can name what is not always there.

include!(concat!(env!("OUT_DIR"), "/prompts.rs"));

/// The whole file `prompts/<name>.md`.
pub fn file(name: &str) -> &'static str {
    let found = PROMPTS.iter().find(|(known, _)| *known == name);
    found
        .map(|(_, text)| *text)
        .unwrap_or_else(|| panic!("no prompts/{name}.md"))
}

/// The names of all files, in order.
pub fn names() -> impl Iterator<Item = &'static str> {
    PROMPTS.iter().map(|(name, _)| *name)
}

/// The name of the section that a line begins, if it begins one.
fn marker(line: &str) -> Option<&str> {
    let name = line
        .trim_end()
        .strip_prefix("<!-- ")?
        .strip_suffix(" -->")?;
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '-');
    plain.then_some(name)
}

/// One text of a file: its main text for `""`, else the section of that
/// name. Without the line break at its end.
pub fn part(name: &str, section: &str) -> &'static str {
    let text = file(name);
    let (mut start, mut found) = (0, section.is_empty());
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if let Some(begins) = marker(line) {
            if found {
                return trimmed(&text[start..at]);
            }
            if begins == section {
                found = true;
                start = at + line.len();
            }
        }
        at += line.len();
    }
    if !found {
        panic!("prompts/{name}.md has no section {section:?}");
    }
    trimmed(&text[start..])
}

fn trimmed(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

/// A key of a line: where it stands, its name, and whether it is written
/// `{{name?}}`.
struct Key<'a> {
    open: usize,
    close: usize,
    name: &'a str,
    optional: bool,
}

/// The keys of a line, in order: what stands between `{{` and `}}`.
fn keys(line: &str) -> Vec<Key<'_>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(open) = line[from..].find("{{") {
        let open = from + open;
        let Some(close) = line[open + 2..].find("}}") else {
            break;
        };
        let close = open + 2 + close;
        let key = &line[open + 2..close];
        let (name, optional) = match key.strip_suffix('?') {
            Some(name) => (name, true),
            None => (key, false),
        };
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
            found.push(Key {
                open,
                close: close + 2,
                name,
                optional,
            });
            from = close + 2;
        } else {
            from = open + 2;
        }
    }
    found
}

/// `template` with its keys replaced by `values`. Each value goes in as it
/// is, in one pass: a `{{key}}` inside a value stays what it is. A key that
/// is not among the values counts as empty.
///
/// A line whose keys are all empty is left out, and so is one of the two
/// blank lines it stood between. A key written `{{key?}}` is part of a
/// sentence that reads well without it: it never takes its line out.
pub fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let value = |key: &str| {
        values
            .iter()
            .find(|(known, _)| *known == key)
            .map_or("", |(_, value)| *value)
    };
    let mut out: Vec<String> = Vec::new();
    // A line was left out right after a blank one: the blank one after it goes too.
    let mut closing = false;
    for line in template.split('\n') {
        let keys = keys(line);
        if keys.is_empty() {
            if line.trim().is_empty() && closing {
                closing = false;
                continue;
            }
            closing = false;
            out.push(line.to_owned());
            continue;
        }
        let needed: Vec<_> = keys.iter().filter(|key| !key.optional).collect();
        if !needed.is_empty() && needed.iter().all(|key| value(key.name).is_empty()) {
            closing = out.last().is_none_or(|last| last.trim().is_empty());
            continue;
        }
        closing = false;
        let (mut filled, mut at) = (String::new(), 0);
        for key in keys {
            filled.push_str(&line[at..key.open]);
            filled.push_str(value(key.name));
            at = key.close;
        }
        filled.push_str(&line[at..]);
        out.push(filled);
    }
    while out.last().is_some_and(|last| last.trim().is_empty()) {
        out.pop();
    }
    out.join("\n")
}

/// `text` if it has at most `budget` bytes, else its beginning up to the end
/// of a line, with `note` after it. `true` when it was cut.
pub fn fit(text: &str, budget: usize, note: &str) -> (String, bool) {
    if text.len() <= budget {
        return (text.to_owned(), false);
    }
    let room = budget.saturating_sub(note.len() + 1);
    let cut = &text[..text.floor_char_boundary(room)];
    // Whole lines, if there is more than one.
    let cut = cut.rfind('\n').map_or(cut, |end| &cut[..end]);
    (format!("{}\n{note}", cut.trim_end()), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_has_a_main_text_and_named_sections() {
        assert!(part("persona", "").starts_with("# Who you are\n"));
        assert!(part("persona", "").ends_with("still applies."));
        assert!(part("skills", "cut").starts_with("(More skills than fit here."));
        // A section may begin with a space or an empty line, which is part of it.
        assert!(part("room", "seen").starts_with(" In this turn"));
        assert!(part("role", "projects").starts_with("\nThe person's projects"));
        // A file without sections is its main text.
        assert_eq!(part("rules", ""), file("rules").trim_end_matches('\n'));
        assert!(names().any(|name| name == "base"));
    }

    #[test]
    fn values_go_in_once_and_empty_lines_go_out() {
        let template = "Hello {{name}}.\nJob: {{about}}\n\n{{soul}}\n\nThe end {{name}}.";
        let filled = fill(template, &[("name", "Ada"), ("about", ""), ("soul", "")]);
        assert_eq!(filled, "Hello Ada.\n\nThe end Ada.");
        let filled = fill(
            template,
            &[
                ("name", "{{soul}}"),
                ("about", "x"),
                ("soul", "kind\n\n\nand calm"),
            ],
        );
        assert_eq!(
            filled,
            "Hello {{soul}}.\nJob: x\n\nkind\n\n\nand calm\n\nThe end {{soul}}."
        );
        // What is no key stays as it is, and so do the blank lines of the text itself.
        assert_eq!(
            fill("a {{ b }} {\"x\": {}}\n\n\nc", &[]),
            "a {{ b }} {\"x\": {}}\n\n\nc"
        );
        // A line that has a value and an empty one stays.
        assert_eq!(fill("{{a}} and {{b}}", &[("a", "one")]), "one and ");
        assert_eq!(fill("x\n{{a}}", &[]), "x");
        // And so does one whose only keys are parts of its sentence.
        assert_eq!(fill("Sent{{how?}}.\nTo: {{whom}}{{how?}}", &[]), "Sent.");
        assert_eq!(fill("Sent{{how?}}.", &[("how", " twice")]), "Sent twice.");
    }

    #[test]
    fn a_text_is_cut_at_the_end_of_a_line() {
        assert_eq!(fit("one\ntwo", 10, "(cut)"), ("one\ntwo".to_owned(), false));
        assert_eq!(
            fit("one\ntwo\nthree four five", 16, "(cut)"),
            ("one\ntwo\n(cut)".to_owned(), true)
        );
        let (cut, was) = fit(&"가".repeat(100), 40, "(cut)");
        assert!(was && cut.len() <= 40 && cut.ends_with("\n(cut)"), "{cut}");
    }
}
