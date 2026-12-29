//! `skills/<name>/SKILL.md`: a folder of instructions a bot reads when it needs
//! them. Only name and description are always in its context.

use serde::Serialize;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::files::write_atomic;
use crate::paths::BotHome;
use crate::registry::Problem;

/// One SKILL.md. Longer reference belongs in files beside it.
pub const MAX_SKILL_BYTES: usize = 64 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 1024;
/// Of a file beside it, in one answer.
const MAX_FILE_BYTES: u64 = 256 * 1024;
pub const FILE: &str = "SKILL.md";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// See `on_request`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub on_request: bool,
    /// See `before`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub before: bool,
    /// See `tags`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub path: PathBuf,
}

impl Skill {
    /// One by what its SKILL.md says, which `parse` has to accept.
    pub fn read(name: &str, text: &str, path: PathBuf) -> io::Result<Self> {
        Ok(Self {
            name: name.to_owned(),
            description: parse(name, text)?,
            on_request: on_request(text),
            before: before(text),
            tags: tags(text),
            path,
        })
    }
}

/// What only Nightherd reads of a skill, under `metadata:` or at the top level.
const WHEN: &str = "nightherd-when";
const TAGS: &str = "nightherd-tags";
/// So many situations one skill is listed under, each a short word.
const MAX_TAGS: usize = 4;
const MAX_TAG_CHARS: usize = 24;

/// The open format's rule: lower case letters, digits and single hyphens.
pub fn validate_name(name: &str) -> io::Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--");
    if ok {
        return Ok(());
    }
    Err(invalid(format!(
        "invalid skill name {name:?}: use 1-64 lower case letters, digits and single hyphens"
    )))
}

/// Checks a SKILL.md against its folder's name and returns its description.
pub fn parse(name: &str, text: &str) -> io::Result<String> {
    if text.len() > MAX_SKILL_BYTES {
        return Err(invalid(format!("a {FILE} can have at most {MAX_SKILL_BYTES} bytes; put the rest in files beside it")));
    }
    let front = frontmatter(text)
        .ok_or_else(|| invalid(format!("{FILE} has to start with --- and name and description, then ---")))?;
    let named = field(front, "name").ok_or_else(|| invalid("the skill has no name"))?;
    if named != name {
        return Err(invalid(format!("the skill is named {named:?}, its folder {name:?}")));
    }
    let description = field(front, "description").filter(|d| !d.is_empty());
    let description = description.ok_or_else(|| invalid("the skill has no description"))?;
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(invalid(format!("a description can have at most {MAX_DESCRIPTION_CHARS} characters")));
    }
    Ok(description)
}

/// Whether its author wants it used only when the person asks for it, or when
/// another skill leads to it. Claude Code, Cursor and Grok Build have the same word for that.
pub fn on_request(text: &str) -> bool {
    frontmatter(text).and_then(|front| field(front, "disable-model-invocation")).is_some_and(|value| value == "true")
}

/// Whether its author wants it read before every job of its kind, even when
/// the bot thinks it knows the way: `nightherd-when: before`. The bot is told
/// so, and nothing more: no tool checks that it did.
pub fn before(text: &str) -> bool {
    meta(text, WHEN).is_some_and(|value| value == "before")
}

/// The situations it is for, as `nightherd-tags: writing, mail` names them:
/// lower case words. A bot with many skills is told them by these.
pub fn tags(text: &str) -> Vec<String> {
    let value = meta(text, TAGS).unwrap_or_default();
    let words = value.trim_matches(['[', ']']).split(',').map(|word| word.trim().trim_matches(['"', '\'']).to_lowercase());
    let plain = |word: &String| !word.is_empty() && word.chars().count() <= MAX_TAG_CHARS && word.chars().all(|c| c.is_alphanumeric() || c == '-');
    let mut tags: Vec<String> = Vec::new();
    for word in words.filter(plain) {
        if !tags.contains(&word) && tags.len() < MAX_TAGS {
            tags.push(word);
        }
    }
    tags
}

/// A SKILL.md from its parts, as a bot or the daemon suggests one.
pub fn page(name: &str, description: &str, instructions: &str) -> String {
    // JSON's quotes are YAML's too, as long as it is one line.
    let description = serde_json::json!(description.split_whitespace().collect::<Vec<_>>().join(" "));
    format!("---\nname: {}\ndescription: {description}\n---\n\n{}\n", name.trim(), instructions.trim())
}

/// The skill folders of a bot: names in order, whatever is inside. A name that
/// cannot be a skill's is a problem.
pub fn folders(dir: &Path) -> io::Result<(Vec<String>, Vec<Problem>)> {
    let (mut names, mut problems) = (Vec::new(), Vec::new());
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((names, problems)),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        match validate_name(&name) {
            Ok(()) => names.push(name),
            Err(e) => problems.push(Problem { id: name, error: e.to_string() }),
        }
    }
    names.sort();
    problems.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((names, problems))
}

/// A SKILL.md as it is on disk. Not text, or far too long, is an error.
pub fn read_text(path: &Path) -> io::Result<String> {
    let size = fs::metadata(path).map_err(|e| io::Error::new(e.kind(), format!("no {FILE}: {e}")))?.len();
    if size > MAX_SKILL_BYTES as u64 {
        return Err(invalid(format!("a {FILE} can have at most {MAX_SKILL_BYTES} bytes; put the rest in files beside it")));
    }
    fs::read_to_string(path).map_err(|e| io::Error::new(e.kind(), format!("{FILE} cannot be read: {e}")))
}

/// The folder of a shared skill, which must not be a link: through one,
/// this would write or remove something that is not among the shared skills.
fn shared_folder(home: &BotHome, name: &str) -> io::Result<PathBuf> {
    validate_name(name)?;
    let dir = home.shared_skills_dir();
    let folder = dir.join(name);
    for place in [&home.shared_dir(), &dir, &folder] {
        if fs::symlink_metadata(place).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(invalid(format!("{} is a link; change what it points to there", place.display())));
        }
    }
    Ok(folder)
}

/// Writes a shared skill of the person's, which every bot has. One of that
/// name that says something else is only replaced with `replace`. Returns
/// whether there was one before.
pub fn shared_write(home: &BotHome, name: &str, text: &str, replace: bool) -> io::Result<bool> {
    parse(name, text)?;
    let folder = shared_folder(home, name)?;
    let path = folder.join(FILE);
    let before = fs::read_to_string(&path).ok();
    if before.as_deref().is_some_and(|before| before != text) && !replace {
        // The kind for "what you hold is out of date"; `service` calls it `conflict`.
        return Err(io::Error::new(
            io::ErrorKind::StaleNetworkFileHandle,
            format!("there is a shared skill {name} already, and it says something else; look at it, or use force"),
        ));
    }
    fs::create_dir_all(&folder)?;
    write_atomic(&path, text.as_bytes())?;
    Ok(before.is_some())
}

/// Removes a shared skill with all that is in its folder.
pub fn shared_delete(home: &BotHome, name: &str) -> io::Result<()> {
    let folder = shared_folder(home, name)?;
    if !folder.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("there is no shared skill {name:?}")));
    }
    fs::remove_dir_all(&folder)
}

/// Copies what a skill has beside its SKILL.md into another skill's folder:
/// plain files and folders, no links.
pub fn copy_beside(from: &Path, to: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (kind, target) = (entry.file_type()?, to.join(entry.file_name()));
        if kind.is_dir() {
            fs::create_dir_all(&target)?;
            copy_beside(&entry.path(), &target)?;
        } else if kind.is_file() && entry.file_name() != FILE {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// What else is in a skill's folder, for the bot to open as it needs.
pub fn files(folder: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut files: Vec<_> = entries.map(|e| e.path()).filter(|p| p.file_name() != Some(FILE.as_ref())).collect();
    files.sort();
    files
}

/// Another text in a skill's folder, and where it is. A link does not lead out of there.
pub fn beside(folder: &Path, file: &str) -> io::Result<(PathBuf, String)> {
    let missing = || io::Error::new(io::ErrorKind::NotFound, format!("the skill has no file {file:?}"));
    let folder = folder.canonicalize()?;
    let path = folder.join(file).canonicalize().map_err(|_| missing())?;
    if !path.starts_with(&folder) || !path.is_file() {
        return Err(missing());
    }
    if fs::metadata(&path)?.len() > MAX_FILE_BYTES {
        return Err(invalid(format!("{file} has more than {MAX_FILE_BYTES} bytes; open it at {}", path.display())));
    }
    let text = fs::read_to_string(&path).map_err(|_| invalid(format!("{file} is no text; it is at {}", path.display())))?;
    Ok((path, text))
}

fn frontmatter(text: &str) -> Option<&str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text.strip_prefix("---")?.trim_start_matches('\r').strip_prefix('\n')?;
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some(&rest[..at]);
        }
        at += line.len();
    }
    None
}

/// A field that is Nightherd's own: at the top level, or one line below
/// `metadata:`, where the open format wants what it does not know.
fn meta(text: &str, key: &str) -> Option<String> {
    let front = frontmatter(text)?;
    if let Some(value) = field(front, key) {
        return Some(value);
    }
    let inner = front.lines().skip_while(|line| line.trim_end() != "metadata:").skip(1);
    let mut inner = inner.take_while(|line| line.starts_with([' ', '\t']) || line.trim().is_empty());
    let value = inner.find_map(|line| line.trim().strip_prefix(key)?.strip_prefix(':'))?.trim();
    let bare = ['"', '\''].iter().find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote));
    Some(bare.unwrap_or(value).to_owned())
}

/// One top-level field of the YAML: plain, quoted, or a `>` or `|` block, on
/// one line in the end. Anything nested is not a field this reads.
fn field(front: &str, key: &str) -> Option<String> {
    let mut lines = front.lines();
    let first = lines.find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?.trim();
    let more = lines.take_while(|line| line.starts_with([' ', '\t']) || line.trim().is_empty());
    let more = more.map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ");
    let block = first.trim_end_matches(['+', '-']);
    let value = match block {
        ">" | "|" => more,
        _ => format!("{first} {more}").trim().to_owned(),
    };
    for quote in ['"', '\''] {
        if let Some(inner) = value.strip_prefix(quote).and_then(|v| v.strip_suffix(quote)) {
            return Some(match quote {
                '"' => inner.replace("\\\"", "\"").replace("\\\\", "\\"),
                _ => inner.replace("''", "'"),
            });
        }
    }
    Some(value)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_description_is_read_in_each_way_yaml_writes_it() {
        for (yaml, expected) in [
            ("description: Review a diff.", "Review a diff."),
            ("description: \"Say \\\"no\\\": when\"", "Say \"no\": when"),
            ("description: 'It''s here'", "It's here"),
            ("description: >-\n  Two\n  lines\nlicense: MIT", "Two lines"),
            ("description: Two\n  lines\nmetadata:\n  description: inner", "Two lines"),
        ] {
            let text = format!("---\nname: diff\n{yaml}\n---\nBody\n---\n");
            assert_eq!(parse("diff", &text).unwrap(), expected, "{yaml}");
            assert_eq!(parse("diff", &text.replace('\n', "\r\n")).unwrap(), expected, "{yaml}");
        }
    }

    #[test]
    fn what_is_no_skill_is_refused() {
        for text in [
            "just text",
            "---\nname: diff\ndescription: x\nnever closed",
            "---\nname: other\ndescription: x\n---\n",
            "---\nname: diff\n---\n",
            "---\nname: diff\ndescription: \"\"\n---\n",
        ] {
            assert!(parse("diff", text).is_err(), "{text}");
        }
        for name in ["", "Diff", "../x", "a/b", "a--b", "-a", "a-", "a.b", "설명"] {
            assert!(validate_name(name).is_err(), "{name}");
        }
        validate_name("review-2").unwrap();
    }

    #[test]
    fn what_a_skill_says_for_nightherd_is_read_where_the_format_allows_it() {
        let skill = |front: &str| format!("---\nname: diff\ndescription: x\n{front}\n---\nnightherd-when: before\n");
        // Below `metadata:`, as the open format wants it, and at the top level.
        for front in [
            "metadata:\n  nightherd-when: before\n  nightherd-tags: Writing, mail",
            "metadata:\n  author: me\n\n  nightherd-tags: [\"writing\", 'mail']\n  nightherd-when: \"before\"",
            "nightherd-when: before\nnightherd-tags: writing,mail,writing",
        ] {
            let text = skill(front);
            assert!(before(&text), "{front}");
            assert_eq!(tags(&text), ["writing", "mail"], "{front}");
            assert!(before(&text.replace('\n', "\r\n")), "{front}");
            assert_eq!(parse("diff", &text).unwrap(), "x");
        }
        // Not in the body, not below another key, and no other word.
        for front in ["license: MIT", "other:\n  nightherd-when: before", "metadata:\n  nightherd-when: after", "metadata:\nlicense: MIT\n  nightherd-when: before"] {
            let text = skill(front);
            assert!(!before(&text) && tags(&text).is_empty(), "{front}");
        }
        let many = skill("nightherd-tags: a, b, c, d, e, not a word, ../x");
        assert_eq!(tags(&many), ["a", "b", "c", "d"]);
        // What a bot suggests is read back as it was meant.
        let made = page(" diff ", "Say \"no\":\n when", "Do it.\n");
        assert_eq!(parse("diff", &made).unwrap(), "Say \"no\": when");
        assert!(made.ends_with("---\n\nDo it.\n"), "{made}");
    }
}
