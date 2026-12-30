//! Memory, persona and skills: the operations, and what a bot is told of them.
//! Looking back at turns for what is worth remembering is in `upkeep`.

use serde_json::{Value, json};
use std::io;

use super::{Params, Reply, Service, ServiceError, to_json};
use crate::audit;
use crate::changes::{BY_USER, Change, ChangeState, Edit, MAX_SOUL_BYTES, Subject};
use crate::config::{BotConfig, MemoryUpdates};
use crate::context::{self, Context};
use crate::prompt;
use crate::prompt::template::{fill, part};
use crate::core::Terminal;
use crate::library::{self, Pack};
use crate::paths::BotHome;
use crate::registry;
use crate::shell::quoted;
use crate::skills;
use crate::store::Store;

const DEFAULT_CHANGES: usize = 50;

impl Service {
    /// The start of a command line that reaches this home's daemon from anywhere.
    pub(super) fn command(&self) -> String {
        [self.program.as_str(), "--home", &self.home.root().to_string_lossy()].map(quoted).join(" ")
    }

    pub(super) fn context(&self, store: &mut Store, config: &BotConfig) -> io::Result<Context> {
        // What its MEMORY.md still says becomes notes first (see `memory::migrate`).
        if let Err(e) = self.memory_moved(store, &config.id) {
            eprintln!("nightherd-botd: cannot move the MEMORY.md of {} into its notes: {e}", config.id);
        }
        for pack in library::chosen(&config.packs) {
            // It names the folder. The bot itself does not need the files.
            if let Err(e) = pack.install(&self.home) {
                eprintln!("nightherd-botd: cannot write the skills of {}: {e}", pack.title);
            }
        }
        // Without the registry it is told what holds for the harnesses of the app.
        let reach = match self.harnesses() {
            Ok(known) => prompt::Reach::among(config, &known),
            Err(_) => prompt::Reach::of(config),
        };
        prompt::compose(&self.home, store, config, &self.command(), &self.part(config), self.now(), reach)
    }

    /// The words to put before the bot's next message, and the context they
    /// stand for. A context that cannot be made never keeps a message back.
    pub(super) fn preface(&self, store: &mut Store, config: &BotConfig, terminal: &Terminal) -> Option<(String, String)> {
        let text = self.context(store, config).map(|c| c.text);
        let preface = text.and_then(|text| {
            let preface = context::preface(&self.home, &config.id, &terminal.address, &text)?;
            Ok(preface.map(|preface| (preface, text)))
        });
        preface.unwrap_or_else(|e| {
            eprintln!("nightherd-botd: cannot tell {} its context: {e}", config.id);
            None
        })
    }

    /// Accepting and undoing are the person's. A program in a bot's own terminal,
    /// or in one started from there, is told so. This stops a bot that follows
    /// its instructions a little too far, not one that sets out to deceive: it
    /// runs as the same user.
    pub(super) fn person_only(&self, params: &Params) -> Result<(), ServiceError> {
        match self.owner(params)? {
            Some(owner) => Err(self.refuse_person_only(&owner)),
            None => Ok(()),
        }
    }

    pub(super) fn context_show(&self, params: Params) -> Reply {
        params.only(&["bot"])?;
        let bot = params.text("bot")?;
        let config = registry::load(&self.home, &bot)?;
        let mut answer = to_json(&self.context(&mut self.store(), &config)?)?;
        answer["bot"] = json!(bot);
        Ok(answer)
    }

    /// What the bot is told of who it is. An edit that is held back is in
    /// `change.show`. Its memory is in `service::memory`.
    pub(super) fn page_show(&self, params: Params, subject: Subject) -> Reply {
        params.only(&["bot"])?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        let mut store = self.store();
        let (text, held) = store.changes.trusted(&self.home, &bot, &subject, self.now())?;
        Ok(json!({ "bot": bot, "text": text.unwrap_or_default(), "limit_bytes": MAX_SOUL_BYTES, "held": held }))
    }

    /// The person's own edit.
    pub(super) fn page_write(&self, params: Params, subject: Subject) -> Reply {
        params.only(&["bot", "text", "summary", "caller"])?;
        self.person_only(&params)?;
        self.change(&params, subject, Edit::Replace(params.text("text")?), BY_USER)
    }

    pub(super) fn skill_list(&self, params: Params) -> Reply {
        params.only(&["bot"])?;
        let bot = params.text("bot")?;
        let config = registry::load(&self.home, &bot)?;
        let own = context::skill_list(&self.home, &mut self.store(), &bot, self.now())?;
        let packs = library::chosen(&config.packs).map(|pack| {
            let new = pack.skills.iter().filter(|skill| !own.has(&skill.name));
            json!({ "id": pack.id, "title": pack.title, "skills": new.collect::<Vec<_>>() })
        });
        let packs = packs.collect::<Vec<_>>();
        let mut answer = to_json(&own)?;
        answer["bot"] = json!(bot);
        answer["packs"] = json!(packs);
        Ok(answer)
    }

    /// One of the bot's own skills, or else a shared one of the person's, or
    /// else one of its packs. `file` is one beside it.
    pub(super) fn skill_show(&self, params: Params) -> Reply {
        params.only(&["bot", "name", "file"])?;
        let (bot, name) = (params.text("bot")?, params.text("name")?);
        let file = params.optional::<String>("file")?;
        let config = registry::load(&self.home, &bot)?;
        let subject = skill(&name)?;
        let (text, held) = self.store().changes.trusted(&self.home, &bot, &subject, self.now())?;
        let Some(mut text) = text else {
            if held {
                return Err(ServiceError::new("held", format!("skill {name:?} waits for the person to look at it")));
            }
            if self.home.shared_skills_dir().join(&name).is_dir() {
                let mut shown = self.shared_shown(&name, file)?;
                shown["bot"] = json!(bot);
                return Ok(shown);
            }
            // One that a plugin brings which is turned on for the bot.
            let (brought, _) = context::plugin_skills(&self.home, &config.plugins);
            if let Some(one) = brought.into_iter().find(|one| one.skill.name == name) {
                let folder = one.skill.path.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
                let (mut path, mut files) = (one.skill.path.clone(), skills::files(&folder));
                let mut text = skills::read_text(&path)?;
                if let Some(file) = file {
                    (path, text) = skills::beside(&folder, &file)?;
                    files.clear();
                }
                return Ok(json!({
                    "bot": bot, "name": name, "description": one.skill.description, "text": text, "held": false, "plugin": one.plugin, "path": path, "files": files,
                }));
            }
            return match library::having(&config.packs, &name) {
                Some(pack) => {
                    let mut shown = self.packed(pack, Some(&name), file)?;
                    shown["bot"] = json!(bot);
                    Ok(shown)
                }
                None => Err(ServiceError::new("not_found", format!("{bot:?} has no skill {name:?}"))),
            };
        };
        let description = skills::parse(&name, &text)?;
        let folder = self.home.bot(&bot)?.skills.join(&name);
        let (mut path, mut files) = (folder.join(skills::FILE), skills::files(&folder));
        if let Some(file) = file {
            (path, text) = skills::beside(&folder, &file)?;
            files.clear();
        }
        Ok(json!({
            "bot": bot, "name": name, "description": description, "text": text, "held": held, "path": path, "files": files,
        }))
    }

    /// A shared skill of the person's, or a file beside it.
    fn shared_shown(&self, name: &str, file: Option<String>) -> Reply {
        let folder = self.home.shared_skills_dir().join(name);
        let mut path = folder.join(skills::FILE);
        if !path.is_file() {
            return Err(ServiceError::new("not_found", format!("there is no shared skill {name:?}")));
        }
        let mut text = skills::read_text(&path)?;
        let description = skills::parse(name, &text)?;
        let mut files = skills::files(&folder);
        if let Some(file) = file {
            (path, text) = skills::beside(&folder, &file)?;
            files.clear();
        }
        Ok(json!({ "name": name, "description": description, "text": text, "held": false, "shared": true, "path": path, "files": files }))
    }

    /// The person's shared skills, which every bot has.
    pub(super) fn shared_skill_list(&self, params: Params) -> Reply {
        params.only(&[])?;
        let (shared, problems) = context::shared_skills(&self.home)?;
        Ok(json!({ "skills": shared, "problems": problems, "folder": self.home.shared_skills_dir() }))
    }

    pub(super) fn shared_skill_show(&self, params: Params) -> Reply {
        params.only(&["name", "file"])?;
        let name = params.text("name")?;
        skills::validate_name(&name)?;
        self.shared_shown(&name, params.optional::<String>("file")?)
    }

    /// The person writes one, or replaces it. A bot never does: what it
    /// suggests waits for them (see `change_approve`).
    pub(super) fn shared_skill_write(&self, params: Params) -> Reply {
        params.only(&["name", "text", "caller"])?;
        self.person_only(&params)?;
        let name = params.text("name")?;
        let replaced = skills::shared_write(&self.home, &name, &params.text("text")?, true)?;
        let summary = format!("the shared skill {name} was {}", if replaced { "changed" } else { "added" });
        self.audited(audit::PERSON, None, "skills", summary, "changed");
        let mut shown = self.shared_shown(&name, None)?;
        shown["replaced"] = json!(replaced);
        Ok(shown)
    }

    pub(super) fn shared_skill_delete(&self, params: Params) -> Reply {
        params.only(&["name", "caller"])?;
        self.person_only(&params)?;
        let name = params.text("name")?;
        skills::shared_delete(&self.home, &name)?;
        self.audited(audit::PERSON, None, "skills", format!("the shared skill {name} was deleted"), "changed");
        Ok(json!({ "deleted": name }))
    }

    /// The person makes one of a bot's own skills a shared one, with the
    /// files beside it. The bot's own is then removed, so that it reads the
    /// shared one like every other bot; with `keep` it stays, and still
    /// comes first for that bot.
    pub(super) fn skill_share(&self, params: Params) -> Reply {
        params.only(&["bot", "name", "keep", "force", "caller"])?;
        self.person_only(&params)?;
        let (bot, name) = (params.text("bot")?, params.text("name")?);
        registry::load(&self.home, &bot)?;
        let subject = skill(&name)?;
        let now = self.now();
        let mut store = self.store();
        let (text, held) = store.changes.trusted(&self.home, &bot, &subject, now)?;
        let Some(text) = text.filter(|_| !held) else {
            let why = if held { "waits for you to look at it" } else { "is not one of its own skills" };
            return Err(ServiceError::new(if held { "held" } else { "not_found" }, format!("{name:?} of {bot:?} {why}")));
        };
        let replaced = skills::shared_write(&self.home, &name, &text, params.flag("force")?)?;
        let own = self.home.bot(&bot)?.skills.join(&name);
        skills::copy_beside(&own, &self.home.shared_skills_dir().join(&name))?;
        let change = match params.flag("keep")? {
            true => None,
            false => {
                let summary = Some("made a shared skill of all bots".to_owned());
                Some(store.changes.propose(&self.home, &bot, subject, Edit::Remove, BY_USER, summary, false, now)?)
            }
        };
        drop(store);
        let how = if replaced { "replaced the shared skill" } else { "became a shared skill" };
        self.audited(audit::PERSON, Some(&bot), "skills", format!("the skill {name} of {bot} {how} {name}"), "changed");
        let mut shown = self.shared_shown(&name, None)?;
        shown["bot"] = json!(bot);
        shown["replaced"] = json!(replaced);
        shown["change"] = json!(change);
        Ok(shown)
    }

    /// A page of a pack: of one of its skills, or without `skill` any other file.
    fn packed(&self, pack: &Pack, skill: Option<&str>, file: Option<String>) -> Reply {
        let missing = |what: &str| ServiceError::new("not_found", format!("{} has no {what}", pack.id));
        let entry = skill.map(|name| pack.skills.iter().find(|skill| skill.name == name).ok_or_else(|| missing(&format!("skill {name:?}")))).transpose()?;
        let wanted = file.as_deref().unwrap_or(skills::FILE);
        let (path, text) = pack.file(skill, wanted).ok_or_else(|| missing(&format!("file {wanted:?}")))?;
        let folder = pack.install(&self.home)?;
        let mut shown = json!({ "pack": pack.id, "text": text, "held": false, "path": folder.join(path), "files": [] });
        if let Some(entry) = entry {
            shown["name"] = json!(entry.name);
            shown["description"] = json!(entry.description);
        }
        if let (Some(entry), None) = (entry, file) {
            let beside = pack.beside(&entry.name).into_iter().map(|file| folder.join("skills").join(&entry.name).join(file));
            shown["files"] = json!(beside.collect::<Vec<_>>());
            shown["note"] = json!(pack.preface(&entry.name));
        }
        Ok(shown)
    }

    pub(super) fn library_list(&self, params: Params) -> Reply {
        params.only(&[])?;
        Ok(json!({ "packs": library::packs(), "folder": library::folder(&self.home) }))
    }

    /// All of a pack, or one of its skills, or a file.
    pub(super) fn library_show(&self, params: Params) -> Reply {
        params.only(&["pack", "name", "file"])?;
        let pack = library::find(&params.text("pack")?)?;
        let (name, file) = (params.optional::<String>("name")?, params.optional::<String>("file")?);
        if name.is_none() && file.is_none() {
            return Ok(json!({ "pack": pack, "path": pack.install(&self.home)? }));
        }
        self.packed(pack, name.as_deref(), file)
    }

    /// The line after "Skills that may fit:" for a message to a bot that has
    /// too many skills to be told what each is for (see
    /// `prompt::fitting_skills`). Never called with the store held.
    pub(super) fn fitting_skills(&self, config: &BotConfig, message: &str) -> Option<String> {
        let list = context::skill_list(&self.home, &mut self.store(), &config.id, self.now()).ok()?;
        prompt::fitting_skills(&prompt::described(config, &list), message)
    }

    /// `/name` begins one of the bot's skills. Whatever else begins with a
    /// slash is for its program.
    pub(super) fn started(&self, text: &str, config: &BotConfig) -> Option<String> {
        let (name, rest) = text.strip_prefix('/')?.split_once(char::is_whitespace).unwrap_or((&text[1..], ""));
        skills::validate_name(name).ok()?;
        let own = self.home.bot(&config.id).ok()?.skills.join(name).join(skills::FILE);
        let shared = self.home.shared_skills_dir().join(name).join(skills::FILE);
        let brought = || context::plugin_skills(&self.home, &config.plugins).0.iter().any(|one| one.skill.name == name);
        if !own.is_file() && !shared.is_file() && !brought() && library::having(&config.packs, name).is_none() {
            return None;
        }
        let tool = if config.integrated() {
            "the tool read_skill, or with "
        } else {
            ""
        };
        let read = format!("{tool}`{} skill show {} {name}`", self.command(), config.id);
        let with = match rest.trim() {
            "" => ".".to_owned(),
            rest => format!(", with this from them:\n\n{rest}"),
        };
        Some(fill(part("turn", "skill"), &[("name", name), ("read", &read), ("with", &with)]))
    }

    pub(super) fn skill_write(&self, params: Params) -> Reply {
        params.only(&["bot", "name", "text", "summary", "caller"])?;
        self.person_only(&params)?;
        self.change(&params, skill(&params.text("name")?)?, Edit::Replace(params.text("text")?), BY_USER)
    }

    pub(super) fn skill_propose(&self, params: Params) -> Reply {
        params.only(&["bot", "name", "text", "summary"])?;
        let edit = Edit::Replace(params.text("text")?);
        self.change(&params, skill(&params.text("name")?)?, edit, &params.text("bot")?)
    }

    pub(super) fn skill_delete(&self, params: Params) -> Reply {
        params.only(&["bot", "name", "caller"])?;
        self.person_only(&params)?;
        self.change(&params, skill(&params.text("name")?)?, Edit::Remove, BY_USER)
    }

    fn change(&self, params: &Params, subject: Subject, edit: Edit, from: &str) -> Reply {
        let bot = params.text("bot")?;
        let config = registry::load(&self.home, &bot)?;
        if from != BY_USER && config.memory_updates == MemoryUpdates::Off {
            return Err(ServiceError::new("not_allowed", format!("{bot:?} does not take proposals")));
        }
        let summary = params.optional::<String>("summary")?;
        let now = self.now();
        let mut store = self.store();
        // What somebody outside had it remember is for the person to accept.
        let auto = config.memory_updates == MemoryUpdates::Auto && !store.outside(&bot);
        let change = store.changes.propose(&self.home, &bot, subject, edit, from, summary, auto, now)?;
        changed(&bot, &change)
    }

    /// Newest first, and without the texts: `change.show` has those.
    pub(super) fn change_list(&self, params: Params) -> Reply {
        params.only(&["bot", "state", "limit"])?;
        let bot = params.text("bot")?;
        let state = params.optional::<ChangeState>("state")?;
        let limit = params.optional("limit")?.unwrap_or(DEFAULT_CHANGES);
        let config = registry::load(&self.home, &bot)?;
        let mut store = self.store();
        // Takes in edits made around the daemon.
        self.context(&mut store, &config)?;
        let changes = store.changes.list(&bot).iter().rev().filter(|c| state.is_none_or(|state| c.state == state));
        let changes = changes.take(limit).map(|change| {
            let mut change = to_json(change)?;
            for text in ["before", "after"] {
                change.as_object_mut().map(|change| change.remove(text));
            }
            Ok(change)
        });
        Ok(json!({ "bot": bot, "changes": changes.collect::<Result<Vec<Value>, ServiceError>>()? }))
    }

    pub(super) fn change_show(&self, params: Params) -> Reply {
        params.only(&["bot", "id"])?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        changed(&bot, self.store().changes.get(&bot, &params.text("id")?)?)
    }

    /// With `shared`, a skill that a bot suggested becomes a shared one of
    /// all bots in place of that bot's own. `replace` then lets it take the
    /// place of a shared one of that name; `force` is only about the bot's
    /// own file having changed since.
    pub(super) fn change_approve(&self, params: Params) -> Reply {
        let shared = params.flag("shared")?;
        // `replace` is about the shared skill of that name: there is none to replace otherwise.
        if !shared && params.flag("replace")? {
            return Err(ServiceError::new("invalid", "replace is for a skill that becomes a shared one (shared)"));
        }
        let answer = self.decide(params, &["bot", "id", "force", "replace", "shared", "caller"], |store, home, bot, params, now| {
            let (id, force) = (params.text("id")?, params.flag("force")?);
            Ok(match shared {
                true => store.changes.share(home, bot, &id, params.flag("replace")?, force, now)?,
                false => store.changes.approve(home, bot, &id, force, now)?,
            })
        })?;
        if shared {
            let (bot, subject) = (answer["bot"].as_str().unwrap_or_default(), answer["change"]["subject"].as_str().unwrap_or_default());
            let summary = format!("{subject}, suggested by {bot}, was made a shared skill of all bots");
            self.audited(audit::PERSON, Some(bot), "skills", summary, "approved");
        }
        Ok(answer)
    }

    pub(super) fn change_reject(&self, params: Params) -> Reply {
        self.decide(params, &["bot", "id", "caller"], |store, home, bot, params, now| {
            Ok(store.changes.reject(home, bot, &params.text("id")?, now)?)
        })
    }

    /// One change by `id`, or the newest to `subject`.
    pub(super) fn change_undo(&self, params: Params) -> Reply {
        self.decide(params, &["bot", "id", "subject", "force", "caller"], |store, home, bot, params, now| {
            let id = params.optional::<String>("id")?;
            let subject = params.optional::<Subject>("subject")?;
            Ok(store.changes.undo(home, bot, id.as_deref(), subject.as_ref(), params.flag("force")?, now)?)
        })
    }

    fn decide(
        &self,
        params: Params,
        known: &[&str],
        act: impl FnOnce(&mut Store, &BotHome, &str, &Params, u64) -> Result<Change, ServiceError>,
    ) -> Reply {
        params.only(known)?;
        self.person_only(&params)?;
        let bot = params.text("bot")?;
        registry::load(&self.home, &bot)?;
        let change = act(&mut self.store(), &self.home, &bot, &params, self.now())?;
        changed(&bot, &change)
    }
}

fn skill(name: &str) -> io::Result<Subject> {
    skills::validate_name(name)?;
    Ok(Subject::Skill(name.to_owned()))
}

fn changed(bot: &str, change: &Change) -> Reply {
    Ok(json!({ "bot": bot, "change": change }))
}
