//! Cards: a short structured view that a bot shows in a chat where a
//! paragraph would be harder to read.
//!
//! A card is one of a few fixed shapes, and nothing else is taken: no HTML,
//! no script, no field that is not named here, and no link that is not
//! `http` or `https`. A window draws each shape itself from plain strings.
//! Drafts and approvals are entries of their own (see `drafts` and
//! `service::safety`), not cards a bot can make.
//!
//! | `kind` | Fields |
//! | --- | --- |
//! | `link` | `title`, `url`, and optionally `summary` |
//! | `items` | `items`: up to 20 of `{text, url?, status?}`, and optionally `title` |
//! | `progress` | `label`, `progress` (0 to 100), and optionally `task`: a subagent's id |
//! | `handoff` | `to`, `what` |
//! | `table` | `columns`: up to 6 names, `rows`: up to 20 rows of as many strings, and optionally `title` |

use serde_json::{Map, Value, json};

use crate::timeline::hide_secrets;

/// The kinds of card there are.
pub const KINDS: [&str; 5] = ["link", "items", "progress", "handoff", "table"];
/// What an item of a list can be at.
pub const STATUSES: [&str; 5] = ["todo", "doing", "done", "failed", "skipped"];

pub const MAX_ITEMS: usize = 20;
pub const MAX_COLUMNS: usize = 6;
pub const MAX_ROWS: usize = 20;
/// A card as a whole is at most this long as JSON.
pub const MAX_CARD_BYTES: usize = 16 * 1024;
const MAX_TITLE: usize = 200;
const MAX_SUMMARY: usize = 1000;
const MAX_URL: usize = 2048;
const MAX_ITEM: usize = 300;
const MAX_CELL: usize = 200;
const MAX_NAME: usize = 100;

/// Whether a line of text may have line breaks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lines {
    One,
    Several,
}

/// The fields of an object, each taken once: what is left over is unknown.
struct Fields<'a> {
    of: String,
    left: Map<String, Value>,
    card: &'a mut Map<String, Value>,
}

impl Fields<'_> {
    /// A text of at most `most` bytes. `needed` says that it cannot be missing.
    fn text(&mut self, name: &str, most: usize, lines: Lines, needed: bool) -> Result<(), String> {
        let of = &self.of;
        let given = self.left.remove(name).filter(|given| !given.is_null());
        let Some(given) = given else {
            return match needed {
                true => Err(format!("{of} needs {name}")),
                false => Ok(()),
            };
        };
        let Some(text) = given.as_str().map(str::trim) else {
            return Err(format!("{name} of {of} is text"));
        };
        if text.is_empty() && needed {
            return Err(format!("{of} needs {name}"));
        }
        if text.is_empty() {
            return Ok(());
        }
        if text.len() > most {
            return Err(format!("{name} of {of} can have at most {most} bytes"));
        }
        let odd = |c: char| c.is_control() && !(lines == Lines::Several && c == '\n');
        if text.chars().any(odd) {
            return Err(format!(
                "{name} of {of} is plain text, without control characters"
            ));
        }
        self.card.insert(name.to_owned(), json!(text));
        Ok(())
    }

    /// A link: `http` or `https`, and nothing else.
    fn url(&mut self, needed: bool) -> Result<(), String> {
        self.text("url", MAX_URL, Lines::One, needed)?;
        match self.card.get("url").and_then(Value::as_str) {
            Some(url) if !is_link(url) => Err(format!(
                "url of {} is not a link that a card shows: only http:// and https:// are, without a name or password in them",
                self.of
            )),
            _ => Ok(()),
        }
    }

    fn take(&mut self, name: &str) -> Option<Value> {
        self.left.remove(name).filter(|given| !given.is_null())
    }

    /// Nothing is left that this shape does not have.
    fn done(self) -> Result<(), String> {
        match self.left.keys().next() {
            Some(unknown) => Err(format!("{} has no {unknown:?}", self.of)),
            None => Ok(()),
        }
    }
}

/// Whether a card shows this link: `http` or `https` to a host, without
/// anything before the host that could be a secret or mislead about where
/// it leads.
pub fn is_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = ["http://", "https://"]
        .iter()
        .find_map(|scheme| lower.strip_prefix(scheme))
    else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let plain = !url.chars().any(|c| c.is_whitespace() || c.is_control());
    plain && url.len() <= MAX_URL && !host.is_empty() && !host.contains(['@', '\\'])
}

fn fields<'a>(
    given: &Value,
    of: &str,
    card: &'a mut Map<String, Value>,
) -> Result<Fields<'a>, String> {
    let Some(left) = given.as_object() else {
        return Err(format!("{of} is an object"));
    };
    Ok(Fields {
        of: of.to_owned(),
        left: left.clone(),
        card,
    })
}

fn list<'a>(
    given: Option<&'a Value>,
    name: &str,
    of: &str,
    most: usize,
) -> Result<&'a Vec<Value>, String> {
    let Some(list) = given.and_then(Value::as_array) else {
        return Err(format!("{of} needs {name}: a list"));
    };
    if list.is_empty() || list.len() > most {
        return Err(format!("{name} of {of} has 1 to {most} entries"));
    }
    Ok(list)
}

/// The card as it is kept, or why what was given is none. Secrets in it are
/// masked as everywhere in a chat; a link that has one is refused, since
/// masking would leave a link to nowhere.
pub fn card(given: &Value) -> Result<Value, String> {
    let mut card = Map::new();
    let mut all = fields(given, "a card", &mut card)?;
    let kind = all.take("kind");
    let Some(kind) = kind.as_ref().and_then(Value::as_str) else {
        return Err(format!("a card needs kind: one of {}", KINDS.join(", ")));
    };
    if !KINDS.contains(&kind) {
        return Err(format!(
            "there is no card of kind {kind:?}: one of {}",
            KINDS.join(", ")
        ));
    }
    all.of = format!("a {kind} card");
    match kind {
        "link" => {
            all.text("title", MAX_TITLE, Lines::One, true)?;
            all.text("summary", MAX_SUMMARY, Lines::Several, false)?;
            all.url(true)?;
        }
        "items" => {
            all.text("title", MAX_TITLE, Lines::One, false)?;
            let given = all.take("items");
            let mut items = Vec::new();
            for given in list(given.as_ref(), "items", &all.of, MAX_ITEMS)? {
                let mut item = Map::new();
                let mut one = fields(given, "an item", &mut item)?;
                one.text("text", MAX_ITEM, Lines::One, true)?;
                one.url(false)?;
                if let Some(status) = one.take("status") {
                    let known = status.as_str().filter(|status| STATUSES.contains(status));
                    let Some(status) = known else {
                        return Err(format!(
                            "status of an item is one of {}",
                            STATUSES.join(", ")
                        ));
                    };
                    one.card.insert("status".into(), json!(status));
                }
                one.done()?;
                items.push(Value::Object(item));
            }
            all.card.insert("items".into(), json!(items));
        }
        "progress" => {
            all.text("label", MAX_TITLE, Lines::One, true)?;
            let progress = all.take("progress");
            let progress = progress.as_ref().and_then(Value::as_f64);
            let Some(progress) = progress.filter(|progress| (0.0..=100.0).contains(progress))
            else {
                return Err("a progress card needs progress: a number from 0 to 100".into());
            };
            all.card
                .insert("progress".into(), json!(progress.round() as u64));
            all.text("task", MAX_NAME, Lines::One, false)?;
        }
        "handoff" => {
            all.text("to", MAX_NAME, Lines::One, true)?;
            all.text("what", MAX_SUMMARY, Lines::Several, true)?;
        }
        _ => {
            all.text("title", MAX_TITLE, Lines::One, false)?;
            let cell = |given: &Value, what: &str| -> Result<Value, String> {
                let Some(text) = given.as_str().map(str::trim) else {
                    return Err(format!("{what} of a table is plain text"));
                };
                if text.len() > MAX_CELL || text.chars().any(char::is_control) {
                    return Err(format!(
                        "{what} of a table has at most {MAX_CELL} bytes on one line"
                    ));
                }
                Ok(json!(text))
            };
            let given = all.take("columns");
            let columns = list(given.as_ref(), "columns", &all.of, MAX_COLUMNS)?;
            let columns = columns.iter().map(|name| cell(name, "a column"));
            let columns = columns.collect::<Result<Vec<_>, _>>()?;
            let given = all.take("rows");
            let mut rows = Vec::new();
            for row in list(given.as_ref(), "rows", &all.of, MAX_ROWS)? {
                let cells = row.as_array().filter(|cells| cells.len() == columns.len());
                let Some(cells) = cells else {
                    return Err(format!(
                        "each row of a table is a list of {} texts, one for each column",
                        columns.len()
                    ));
                };
                let cells = cells.iter().map(|text| cell(text, "a cell"));
                rows.push(json!(cells.collect::<Result<Vec<_>, _>>()?));
            }
            all.card.insert("columns".into(), json!(columns));
            all.card.insert("rows".into(), json!(rows));
        }
    }
    all.done()?;
    card.insert("kind".into(), json!(kind));
    let mut card = Value::Object(card);
    hide_secrets(&mut card);
    // A link with a secret in it leads nowhere once that is masked.
    let broken = {
        let item_links = card["items"].as_array().into_iter().flatten();
        let mut links = item_links.map(|item| &item["url"]).chain([&card["url"]]);
        links.any(|url| url.as_str().is_some_and(|url| !is_link(url)))
    };
    if broken {
        return Err("a link of the card has a secret in it: leave that out of the link".into());
    }
    if card.to_string().len() > MAX_CARD_BYTES {
        return Err(format!(
            "a card can have at most {MAX_CARD_BYTES} bytes in all; say the rest in your answer"
        ));
    }
    Ok(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_shape_is_taken_as_it_is_named() {
        let link = json!({"kind": "link", "title": " The plan ", "summary": "Two\nlines", "url": "https://example.com/a?b=1#c"});
        assert_eq!(
            card(&link).unwrap(),
            json!({"kind": "link", "title": "The plan", "summary": "Two\nlines", "url": "https://example.com/a?b=1#c"})
        );
        let items = json!({"kind": "items", "title": "To do", "items": [
            {"text": "Book the room", "status": "done"},
            {"text": "Send the agenda", "url": "http://example.com/agenda", "status": "todo"},
            {"text": "Plain"},
        ]});
        assert_eq!(card(&items).unwrap(), items);
        let progress =
            json!({"kind": "progress", "label": "Indexing", "progress": 41.6, "task": "t-1"});
        assert_eq!(
            card(&progress).unwrap(),
            json!({"kind": "progress", "label": "Indexing", "progress": 42, "task": "t-1"})
        );
        let handoff = json!({"kind": "handoff", "to": "bob", "what": "The literature search"});
        assert_eq!(card(&handoff).unwrap(), handoff);
        let table = json!({"kind": "table", "columns": ["Name", "Price"], "rows": [["A", "1"], ["B", "2"]]});
        assert_eq!(card(&table).unwrap(), table);
        // What is not given is not there, also as null or as nothing.
        let bare =
            json!({"kind": "link", "title": "T", "url": "https://example.com", "summary": null});
        assert_eq!(card(&bare).unwrap().get("summary"), None);
    }

    #[test]
    fn nothing_else_is_a_card() {
        let no = |given: Value| card(&given).unwrap_err();
        assert!(no(json!("text")).contains("object"));
        assert!(no(json!({"title": "T"})).contains("kind"));
        for kind in ["draft", "approval", "html", ""] {
            assert!(no(json!({"kind": kind, "title": "T"})).contains("no card of kind"));
        }
        // An unknown field, also inside an item.
        let extra =
            json!({"kind": "link", "title": "T", "url": "https://example.com", "html": "<b>"});
        assert!(no(extra).contains("\"html\""));
        let extra = json!({"kind": "items", "items": [{"text": "A", "onclick": "x"}]});
        assert!(no(extra).contains("\"onclick\""));
        // A field of another shape.
        let mixed = json!({"kind": "handoff", "to": "bob", "what": "It", "rows": []});
        assert!(no(mixed).contains("\"rows\""));
        // What is needed, and of the right type.
        assert!(no(json!({"kind": "link", "title": "T"})).contains("needs url"));
        assert!(
            no(json!({"kind": "link", "title": " ", "url": "https://example.com"}))
                .contains("needs title")
        );
        assert!(
            no(json!({"kind": "link", "title": 1, "url": "https://example.com"}))
                .contains("is text")
        );
        assert!(no(json!({"kind": "items", "items": []})).contains("1 to 20"));
        assert!(
            no(json!({"kind": "items", "items": [{"text": "A", "status": "green"}]}))
                .contains("status")
        );
        assert!(
            no(json!({"kind": "progress", "label": "L", "progress": 101})).contains("0 to 100")
        );
        assert!(
            no(json!({"kind": "progress", "label": "L", "progress": "half"})).contains("0 to 100")
        );
        assert!(
            no(json!({"kind": "table", "columns": ["A", "B"], "rows": [["1"]]}))
                .contains("one for each column")
        );
        assert!(
            no(json!({"kind": "table", "columns": ["A"], "rows": [[1]]})).contains("plain text")
        );
        assert!(
            no(json!({"kind": "table", "columns": ["A"], "rows": [[{"html": "x"}]]}))
                .contains("plain text")
        );
    }

    #[test]
    fn sizes_are_bounded() {
        let no = |given: Value| card(&given).unwrap_err();
        let long = "x".repeat(MAX_TITLE + 1);
        assert!(
            no(json!({"kind": "link", "title": long, "url": "https://example.com"}))
                .contains("at most")
        );
        let many: Vec<Value> = (0..=MAX_ITEMS)
            .map(|n| json!({"text": format!("{n}")}))
            .collect();
        assert!(no(json!({"kind": "items", "items": many})).contains("1 to 20"));
        let wide: Vec<String> = (0..=MAX_COLUMNS).map(|n| format!("{n}")).collect();
        assert!(no(json!({"kind": "table", "columns": wide, "rows": [[]]})).contains("1 to 6"));
        let rows: Vec<Value> = (0..=MAX_ROWS).map(|_| json!(["x"])).collect();
        assert!(no(json!({"kind": "table", "columns": ["A"], "rows": rows})).contains("1 to 20"));
        let cell = "x".repeat(MAX_CELL + 1);
        assert!(
            no(json!({"kind": "table", "columns": ["A"], "rows": [[cell]]})).contains("at most")
        );
        assert!(
            no(json!({"kind": "link", "title": "A\u{7}B", "url": "https://example.com"}))
                .contains("control")
        );
        // All of it together.
        let cell = "x".repeat(MAX_CELL);
        let row: Vec<&str> = vec![&cell; MAX_COLUMNS];
        let rows: Vec<Value> = (0..MAX_ROWS).map(|_| json!(row)).collect();
        let columns: Vec<&str> = vec!["c"; MAX_COLUMNS];
        assert!(no(json!({"kind": "table", "columns": columns, "rows": rows})).contains("in all"));
    }

    #[test]
    fn only_web_links_are_links() {
        for url in [
            "https://example.com",
            "HTTP://Example.com/a b".replace(' ', "%20").as_str(),
            "https://example.com/@ada",
        ] {
            assert!(is_link(url), "{url}");
        }
        let bad = [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<b>",
            "ftp://example.com",
            "//example.com",
            "example.com",
            "https://",
            "https:///path",
            "https://user:pass@example.com/",
            "https://example.com/a b",
            "https://example.com/\n",
            " https://example.com",
            "nightherd://open",
        ];
        for url in bad {
            assert!(!is_link(url), "{url}");
            // Space around a link is not part of it.
            let given = json!({"kind": "link", "title": "T", "url": url});
            assert!(card(&given).is_err() || url.trim() != url, "{url}");
        }
        let item = json!({"kind": "items", "items": [{"text": "A", "url": "javascript:x"}]});
        assert!(card(&item).unwrap_err().contains("http"));
    }

    #[test]
    fn secrets_are_masked_and_a_link_with_one_is_refused() {
        let token = format!("ghp_{}", "a1".repeat(18));
        let given = json!({"kind": "handoff", "to": "bob", "what": format!("Use {token}")});
        assert_eq!(card(&given).unwrap()["what"], "Use [hidden: github_token]");
        let table = json!({"kind": "table", "columns": ["Key"], "rows": [[token]]});
        assert_eq!(
            card(&table).unwrap()["rows"][0][0],
            "[hidden: github_token]"
        );
        let link = json!({"kind": "link", "title": "T", "url": format!("https://example.com/?token={token}")});
        assert!(card(&link).unwrap_err().contains("secret"));
    }
}
