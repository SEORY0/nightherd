//! How what a bot is told reaches it, and its skills as they can be used.
//! The text itself is put together in `prompt`.
//!
//! claude gets it with its system prompt when its terminal starts, codex is
//! told to read it. Any other program, and every program after something changed,
//! is told in front of its next message to read the file that has it.
//! `<home>/.state/context/<id>.json` remembers which terminal was told what,
//! so nothing is said twice.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::PathBuf;

use crate::changes::Subject;
use crate::connectors::Plugins;
use crate::files::write_atomic;
use crate::paths::{BotHome, validate_bot_id};
use crate::prompt::template::{fill, part};
use crate::prompt::Layer;
use crate::registry::{self, Problem};
use crate::replies::{CLAUDE, CODEX, GROK, toml_string};
use crate::skills::{self, Skill};
use crate::store::{Store, create_private_dir};

/// Typed in only when its file cannot be written, and then only up to this
/// size: a message may be up to `store::MAX_TEXT_BYTES`, and Windows caps the
/// command line that takes both at 32,767 characters.
const MAX_INLINE_BYTES: usize = 6_000;

/// Put together from the bot's files as they are now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Context {
    /// Never empty when it was put together: every bot is told how to work.
    pub text: String,
    /// The layers of the text in their order, with what each takes (see `prompt`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<Layer>,
    /// Edits made around the daemon that wait for the person. What was there before is told instead.
    pub held: Vec<Subject>,
    /// Files that could not be used, by subject.
    pub problems: Vec<Problem>,
}

/// A skill that a plugin brings (`skills/<name>/SKILL.md` in the plugin's
/// folder), and which plugin that is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PluginSkill {
    pub plugin: String,
    #[serde(flatten)]
    pub skill: Skill,
}

/// One bot's skills that can be used, those held back, and those that are
/// broken; the person's shared skills, which every bot has, but for those
/// that the bot has one of its own for; and the skills of the plugins that
/// are turned on for it, but for those that one of the former stands for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SkillList {
    pub skills: Vec<Skill>,
    pub held: Vec<String>,
    pub problems: Vec<Problem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<Skill>,
    /// Shared skills that cannot be used, by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shared_problems: Vec<Problem>,
    /// What the bot's plugins bring, in the order of the plugins' ids.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin: Vec<PluginSkill>,
    /// Plugin skills that cannot be used, as `<plugin>/<name>`. They take
    /// nobody's place.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_problems: Vec<Problem>,
    /// Folders of the bot's that have no SKILL.md and none that is held back:
    /// what is left of a skill, and not one. They are among the problems, and
    /// take nobody's place.
    #[serde(skip)]
    pub leftover: Vec<String>,
}

impl SkillList {
    /// Whether the bot has one of its own by this name, in whatever state.
    /// A folder without a SKILL.md is none: a shared skill of that name, or
    /// a pack's, is not kept from the bot by what a removed one left behind.
    pub fn own(&self, name: &str) -> bool {
        self.skills.iter().any(|skill| skill.name == name)
            || self.held.iter().any(|held| held == name)
            || self.problems.iter().any(|problem| problem.id == name && !self.leftover.contains(&problem.id))
    }

    /// Whether there is one of this name before a plugin's: the bot's own,
    /// or a shared one, in whatever state.
    fn before_plugins(&self, name: &str) -> bool {
        self.own(name)
            || self.shared.iter().any(|skill| skill.name == name)
            || self.shared_problems.iter().any(|problem| problem.id == name)
    }

    /// Whether there is one of this name before the app's: the bot's own, a
    /// shared one (in whatever state), or one of a plugin that is turned on
    /// for it. It then takes the place of the app's.
    pub fn has(&self, name: &str) -> bool {
        self.before_plugins(name) || self.plugin.iter().any(|one| one.skill.name == name)
    }

    /// Its own, the shared ones and its plugins', as they are told: its own
    /// first, a plugin's last.
    pub fn told(&self) -> impl Iterator<Item = &Skill> {
        let plugin = self.plugin.iter().map(|one| &one.skill);
        self.skills.iter().chain(&self.shared).chain(plugin)
    }
}

/// The person's shared skills, by name, and those that cannot be used. The
/// files are the person's and read as they are, like their `base.md`.
pub fn shared_skills(home: &BotHome) -> io::Result<(Vec<Skill>, Vec<Problem>)> {
    let dir = home.shared_skills_dir();
    let (names, mut problems) = skills::folders(&dir)?;
    let mut shared = Vec::new();
    for name in names {
        let path = dir.join(&name).join(skills::FILE);
        let read = skills::read_text(&path).and_then(|text| Skill::read(&name, &text, path));
        match read {
            Ok(skill) => shared.push(skill),
            Err(e) => problems.push(Problem { id: name, error: e.to_string() }),
        }
    }
    problems.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((shared, problems))
}

/// Whether something at `path` is there without being a link: what a plugin
/// brings is read from its own folder and from nowhere a link leads.
fn plain_dir(path: &std::path::Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// The skills of the plugins `plugins` (a bot's, by id), each plugin's by
/// name, and those that cannot be used. A plugin that is not there brings
/// none. The first plugin that has a name keeps it.
pub fn plugin_skills(home: &BotHome, plugins: &[String]) -> (Vec<PluginSkill>, Vec<Problem>) {
    let known = Plugins::new(home);
    let (mut all, mut problems): (Vec<PluginSkill>, Vec<Problem>) = (Vec::new(), Vec::new());
    let mut ids: Vec<&String> = plugins.iter().collect();
    ids.sort();
    ids.dedup();
    for id in ids {
        if !known.exists(id) {
            continue;
        }
        let dir = known.dir().join(id).join("skills");
        if !plain_dir(&dir) {
            continue;
        }
        let (names, unnamed) = match skills::folders(&dir) {
            Ok(found) => found,
            Err(e) => {
                problems.push(Problem { id: format!("{id}/*"), error: e.to_string() });
                continue;
            }
        };
        problems.extend(unnamed.into_iter().map(|p| Problem { id: format!("{id}/{}", p.id), ..p }));
        for name in names {
            if all.iter().any(|one| one.skill.name == name) {
                continue;
            }
            let folder = dir.join(&name);
            let path = folder.join(skills::FILE);
            let read = match plain_dir(&folder) {
                true => skills::read_text(&path).and_then(|text| Skill::read(&name, &text, path)),
                false => Err(io::Error::new(io::ErrorKind::InvalidInput, "the skill's folder is a link")),
            };
            match read {
                Ok(skill) => all.push(PluginSkill { plugin: id.clone(), skill }),
                Err(e) => problems.push(Problem { id: format!("{id}/{name}"), error: e.to_string() }),
            }
        }
    }
    (all, problems)
}

pub fn skill_list(home: &BotHome, store: &mut Store, bot: &str, now: u64) -> io::Result<SkillList> {
    let dir = home.bot(bot)?.skills;
    let (names, problems) = skills::folders(&dir)?;
    let mut list = SkillList { problems, ..Default::default() };
    for name in names {
        let used = store.changes.trusted(home, bot, &Subject::Skill(name.clone()), now).and_then(|(text, held)| {
            if held {
                list.held.push(name.clone());
            }
            let path = dir.join(&name).join(skills::FILE);
            match text {
                Some(text) => Ok(Some(Skill::read(&name, &text, path)?)),
                None if held => Ok(None),
                None => {
                    list.leftover.push(name.clone());
                    Err(io::Error::new(io::ErrorKind::NotFound, format!("no {}", skills::FILE)))
                }
            }
        });
        match used {
            Ok(Some(skill)) => list.skills.push(skill),
            Ok(None) => {}
            Err(e) => list.problems.push(Problem { id: name, error: e.to_string() }),
        }
    }
    // Shared skills that cannot be read at all keep no bot from its own.
    match shared_skills(home) {
        Ok((shared, problems)) => {
            list.shared = shared.into_iter().filter(|skill| !list.own(&skill.name)).collect();
            list.shared_problems = problems.into_iter().filter(|problem| !list.own(&problem.id)).collect();
        }
        Err(e) => list.shared_problems.push(Problem { id: "*".into(), error: e.to_string() }),
    }
    // What the plugins bring that are turned on for it. A bot that cannot
    // be read has none.
    let plugins = registry::load(home, bot).map(|config| config.plugins).unwrap_or_default();
    let (plugin, problems) = plugin_skills(home, &plugins);
    list.plugin = plugin.into_iter().filter(|one| !list.before_plugins(&one.skill.name)).collect();
    list.plugin_problems = problems;
    Ok(list)
}

/// Skills by name, description and whether they are only for when somebody asks.
/// Of those, the name is enough. With `clip`, a description has at most so
/// many characters, and with none of them the skills are only named.
pub(crate) fn skill_lines<'a>(skills: impl Iterator<Item = (&'a str, &'a str, bool)>, clip: Option<usize>) -> Vec<String> {
    let (asked, open): (Vec<_>, Vec<_>) = skills.partition(|(.., on_request)| *on_request);
    let described = |description: &str| match clip {
        Some(most) if description.chars().count() > most => format!("{}…", description.chars().take(most).collect::<String>().trim_end()),
        _ => description.to_owned(),
    };
    let names = |skills: &[(&str, &str, bool)]| skills.iter().map(|(name, ..)| *name).collect::<Vec<_>>().join(", ");
    let mut parts = Vec::new();
    if !open.is_empty() && clip == Some(0) {
        parts.push(fill(part("skills", "names"), &[("names", &names(&open))]));
    } else if !open.is_empty() {
        let open: Vec<_> = open.iter().map(|(name, description, _)| format!("- {name}: {}", described(description))).collect();
        parts.push(open.join("\n"));
    }
    if !asked.is_empty() {
        parts.push(fill(part("skills", "on-request"), &[("names", &names(&asked))]));
    }
    parts
}

/// Which terminal was told what.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Told {
    terminal: String,
    text: String,
}

fn path(home: &BotHome, bot: &str, extension: &str) -> io::Result<PathBuf> {
    validate_bot_id(bot)?;
    Ok(home.state_dir().join("context").join(format!("{bot}.{extension}")))
}

/// The file the bot reads, or its harness does.
fn write(home: &BotHome, bot: &str, text: &str) -> io::Result<PathBuf> {
    create_private_dir(&home.state_dir().join("context"))?;
    let path = path(home, bot, "md")?;
    write_atomic(&path, text.as_bytes())?;
    Ok(path)
}

/// The file that a session without a terminal has its context from.
pub fn prompt_file(home: &BotHome, bot: &str, text: &str) -> io::Result<PathBuf> {
    write(home, bot, text)
}

/// What to add to a harness's command line so that it knows the context from
/// the start; nothing for a program whose options are not known, or for no context.
pub fn launch_args(home: &BotHome, harness: &str, bot: &str, text: &str) -> io::Result<Vec<String>> {
    if text.is_empty() || ![CLAUDE, CODEX].contains(&harness) {
        return Ok(Vec::new());
    }
    let path = write(home, bot, text)?.to_string_lossy().into_owned();
    Ok(match harness {
        CLAUDE => vec!["--append-system-prompt-file".into(), path],
        // The text itself would be in the process list for everyone on the machine.
        _ => {
            let read = format!("Before your first answer, read the file {path}. It says who you are, what you remember and which skills you have.");
            vec!["-c".into(), format!("developer_instructions={}", toml_string(&read))]
        }
    })
}

/// The words that give Grok Build a job when it starts. The job is in a file,
/// since everyone on the machine can see a command line.
pub fn job_args(home: &BotHome, harness: &str, id: &str, job: &str) -> io::Result<Vec<String>> {
    if harness != GROK {
        return Ok(Vec::new());
    }
    Ok(vec![format!("Read the file {} and do the job in it.", write(home, id, job)?.display())])
}

/// Remembers that the program in `terminal` knows `text`.
pub fn told(home: &BotHome, bot: &str, terminal: &str, text: &str) -> io::Result<()> {
    create_private_dir(&home.state_dir().join("context"))?;
    let told = Told { terminal: terminal.to_owned(), text: text.to_owned() };
    write_atomic(&path(home, bot, "json")?, &serde_json::to_vec(&told)?)
}

/// What to say before the next message: nothing if the program in `terminal`
/// knows `text` already. It is a line that names the file with the text, which
/// costs a terminal a few words instead of some thousand. The text itself is
/// typed only when no file can be written.
pub fn preface(home: &BotHome, bot: &str, terminal: &str, text: &str) -> io::Result<Option<String>> {
    let known = fs::read(path(home, bot, "json")?).ok();
    let known = known.and_then(|json| serde_json::from_slice::<Told>(&json).ok()).filter(|t| t.terminal == terminal);
    let intro = match &known {
        Some(known) if known.text == text => return Ok(None),
        None if text.is_empty() => return Ok(None),
        Some(known) if !known.text.is_empty() => part("turn", "changed"),
        _ => part("turn", "new"),
    };
    let body = if text.is_empty() {
        part("turn", "nothing").to_owned()
    } else {
        match write(home, bot, text) {
            Ok(path) => fill(part("turn", "file"), &[("path", &path.display().to_string())]),
            Err(e) if text.len() <= MAX_INLINE_BYTES => {
                eprintln!("nightherd-botd: cannot write what {bot} is told to a file, so it is typed: {e}");
                text.trim_end().to_owned()
            }
            Err(e) => return Err(e),
        }
    };
    Ok(Some(format!("{intro}\n\n{body}\n\n{}\n\n", part("turn", "message"))))
}

/// Takes forgotten facts out of what is kept of a bot's context: the file it
/// reads, and the record of what its terminal was told. Facts stand there
/// as lines that begin with their ids (see `memory::told`).
pub fn forget_facts(home: &BotHome, bot: &str, ids: &[&str]) -> io::Result<()> {
    let gone = |line: &str| ids.iter().any(|id| line.starts_with(&format!("- [{id}] ")));
    let without = |text: &str| -> Option<String> {
        let found = text.lines().any(gone);
        found.then(|| text.split_inclusive('\n').filter(|line| !gone(line)).collect())
    };
    let page = path(home, bot, "md")?;
    if let Some(text) = fs::read_to_string(&page).ok().and_then(|text| without(&text)) {
        write_atomic(&page, text.as_bytes())?;
    }
    let record = path(home, bot, "json")?;
    let known = fs::read(&record).ok().and_then(|json| serde_json::from_slice::<Told>(&json).ok());
    if let Some(mut known) = known
        && let Some(text) = without(&known.text)
    {
        known.text = text;
        write_atomic(&record, &serde_json::to_vec(&known)?)?;
    }
    Ok(())
}

/// After the bot is deleted. What is left behind does no harm: a new bot's
/// terminal has another address.
pub fn forget(home: &BotHome, bot: &str) {
    for extension in ["md", "json"] {
        if let Ok(path) = path(home, bot, extension) {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_terminal_is_told_once_and_again_after_a_change() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let say = |terminal: &str, text: &str| preface(&home, "ada", terminal, text).unwrap();
        assert_eq!(say("t1", ""), None);
        // By the name of its file, not by the text.
        let first = say("t1", "be kind").unwrap();
        assert!(first.contains("ada.md") && !first.contains("be kind") && first.len() < 400, "{first}");
        assert_eq!(fs::read_to_string(path(&home, "ada", "md").unwrap()).unwrap(), "be kind");
        told(&home, "ada", "t1", "be kind").unwrap();
        assert_eq!(say("t1", "be kind"), None);
        assert!(say("t2", "be kind").unwrap().starts_with("[nightherd] Who you are"));
        assert!(say("t1", "be brief").unwrap().starts_with("[nightherd] Your persona, memory or skills changed"));
        assert!(say("t1", "").unwrap().contains("nothing any more"));
        let long = "x".repeat(MAX_INLINE_BYTES + 1);
        let pointer = say("t1", &long).unwrap();
        assert!(pointer.len() < 1000 && pointer.contains("ada.md"), "{pointer}");
        assert_eq!(fs::read_to_string(path(&home, "ada", "md").unwrap()).unwrap(), long);
        forget(&home, "ada");
        assert!(say("t1", "be kind").unwrap().starts_with("[nightherd] Who you are"));
        // Where no file can be written the text itself is typed, if it is short.
        fs::remove_dir_all(home.state_dir().join("context")).unwrap();
        fs::write(home.state_dir().join("context"), "in the way").unwrap();
        let preface = |text: &str| super::preface(&home, "ada", "t9", text);
        assert!(preface("be kind").unwrap().unwrap().contains("be kind"));
        assert!(preface(&long).is_err());
    }

    #[test]
    fn known_harnesses_get_it_at_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let claude = launch_args(&home, CLAUDE, "ada", "be kind").unwrap();
        assert_eq!(claude[0], "--append-system-prompt-file");
        assert_eq!(fs::read_to_string(&claude[1]).unwrap(), "be kind");
        let codex = launch_args(&home, CODEX, "ada", "be kind").unwrap();
        assert!(codex[1].starts_with("developer_instructions='Before") && !codex[1].contains("be kind"), "{codex:?}");
        assert!(launch_args(&home, "mine", "ada", "be kind").unwrap().is_empty());
        assert!(launch_args(&home, CLAUDE, "ada", "").unwrap().is_empty());
    }
}
