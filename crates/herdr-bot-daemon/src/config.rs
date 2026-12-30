//! Per-bot `bot.json`: a versioned schema that still reads Phase 0 manifests.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::files::write_atomic;
use crate::harness::registry::{self as harnesses, Harness, Protocol, Verification};
use crate::mentions;
use crate::paths::{BotPaths, validate_bot_id};
use crate::replies::{CLAUDE, CODEX, GROK};
use crate::tasks::approves_itself;

/// The `bot.json` schema this build writes. Phase 0 files carry no version and read as 0.
pub const CONFIG_VERSION: u32 = 1;
pub const DEFAULT_HARNESS: &str = "claude";
pub const DEFAULT_REFLECT_EVERY: u32 = 20;
const MAX_ABOUT_CHARS: usize = 200;
/// Programs that can take a coding job.
pub const CODING_AGENTS: [&str; 3] = [CLAUDE, CODEX, GROK];
/// Labels bots cannot set: the daemon puts them on terminals itself, the
/// bots' and its own.
pub const RESERVED_LABELS: [&str; 4] = [
    crate::core::BOT_LABEL,
    crate::core::SEEN_LABEL,
    crate::core::DAEMON_LABEL,
    crate::core::TASK_LABEL,
];

/// On-disk identity and launch settings for one bot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BotConfig {
    #[serde(default)]
    pub version: u32,
    pub id: String,
    pub name: String,
    /// A harness of the registry (`harness::registry`), or any name when `command` says what to run.
    #[serde(default = "default_harness")]
    pub harness: String,
    /// How its program is run. Left out by earlier builds: decided at its next start
    /// (see [`BotConfig::default_driver`]) and kept from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<Driver>,
    /// The program and its arguments, used exactly as given instead of the harness's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What it may do without asking the person first.
    #[serde(default)]
    pub autonomy: Autonomy,
    /// Whether `autonomy` was said since there is `balanced`: by the person, or
    /// by the daemon when it made the bot or moved it there. A file without it
    /// is from before, and its `ask` was only what every bot began with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub autonomy_settled: bool,
    /// Where the harness starts; the bot's own directory when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    /// Extra labels for the bot's terminal.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// What happens to what the bot wants to remember.
    #[serde(default)]
    pub memory_updates: MemoryUpdates,
    /// Whether `memory_updates` was said since `auto` is what a bot begins
    /// with: by the person, or by the daemon when it made the bot or moved it
    /// there. A file without it is from before, and its `review` was only
    /// what every bot began with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub memory_settled: bool,
    /// After how many turns the bot is asked what is worth remembering; 0 for never.
    #[serde(default = "default_reflect_every")]
    pub reflect_every: u32,
    /// What it is for, in a line: for lists, and for the main bot, which passes
    /// work on by it. The bot itself is not told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// The color it is shown in: a word the app knows, or `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// The shape it is drawn in: a word the app knows. One that it doesn't know
    /// may come from a newer app, and stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
    /// Which of the app's skills it has beside its own: ids of packs in `library`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packs: Vec<String>,
    /// Whether `packs` was said since every bot begins with `core`: by the
    /// person, or by the daemon when it made the bot or gave it that pack. A
    /// file without it is from before, and gets `core` once (see
    /// `Service::packs_recover`); after that, a list without it is meant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub packs_settled: bool,
    /// The plugins it may use: ids of what the person connected (see
    /// `connectors`). Only the person changes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<String>,
    /// The daemon runs harmless tools that the bot calls from blocks in its
    /// answers (see `harness::terminal::blocks`): for a program in a terminal
    /// that has neither MCP nor a shell. Only the person turns it on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reply_tools: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Fields this build doesn't know, kept when the file is rewritten.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryUpdates {
    /// Each fact the bot saves waits for the person, and it corrects and
    /// forgets nothing itself.
    Review,
    /// Saved at once, unless the guard finds something. New skills still wait.
    #[default]
    Auto,
    /// The bot saves nothing and is not asked to.
    Off,
}

/// How a bot's program is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    /// As a child of the daemon, by the protocol that the registry has for its harness.
    Structured,
    /// The same by ACP: also a `command`, which is then taken for an ACP agent.
    Acp,
    /// In a herdr-core terminal.
    Terminal,
}

impl Driver {
    /// Whether it runs without a terminal.
    pub fn structured(self) -> bool {
        self != Driver::Terminal
    }
}

/// How far a bot goes before it asks the person. None of these makes it
/// approve everything: that takes a `command`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Autonomy {
    /// It changes files where it works, the daemon's safety review looks at the
    /// rest, and deleting, sending and buying wait for the person (see
    /// `review`). In a terminal its program asks as it does by itself, and only
    /// the daemon's own tools are reviewed.
    #[default]
    Balanced,
    /// As the harness starts by itself: it asks about everything.
    Ask,
    /// It changes files where it works, and asks for the rest.
    Edits,
    /// The harness's own reviewer decides what the person has to see.
    Auto,
}

/// The Phase 0 name for [`BotConfig`].
pub type BotManifest = BotConfig;

fn default_harness() -> String {
    DEFAULT_HARNESS.into()
}

fn default_reflect_every() -> u32 {
    DEFAULT_REFLECT_EVERY
}

impl BotConfig {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> io::Result<Self> {
        let config = Self {
            version: CONFIG_VERSION,
            id: id.into(),
            name: name.into(),
            harness: default_harness(),
            driver: None,
            command: None,
            model: None,
            autonomy: Autonomy::default(),
            autonomy_settled: true,
            working_directory: None,
            labels: BTreeMap::new(),
            memory_updates: MemoryUpdates::default(),
            memory_settled: true,
            reflect_every: DEFAULT_REFLECT_EVERY,
            about: None,
            color: None,
            shape: None,
            packs: crate::library::usual(),
            packs_settled: true,
            plugins: Vec::new(),
            reply_tools: false,
            created_at: None,
            updated_at: None,
            extra: Map::new(),
        };
        validate_bot_id(&config.id)?;
        Ok(config)
    }

    /// Reads any version up to this build's and upgrades it in memory; the file
    /// changes on the next save.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let mut config: Self = serde_json::from_str(&text).map_err(invalid_data)?;
        if config.version > CONFIG_VERSION {
            return Err(invalid_data(format!(
                "{} has version {}; this nightherd-botd reads up to {CONFIG_VERSION}",
                path.display(),
                config.version
            )));
        }
        own_id(&config.id)?;
        config.version = CONFIG_VERSION;
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        validate_bot_id(&self.id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut text = serde_json::to_string_pretty(self).map_err(invalid_data)?;
        text.push('\n');
        write_atomic(path, text.as_bytes())
    }

    pub fn write_into(&self, paths: &BotPaths) -> io::Result<()> {
        if paths.id != self.id {
            return Err(invalid("manifest id does not match bot directory"));
        }
        paths.ensure_layout()?;
        self.save(&paths.manifest)
    }

    /// Whether the settings make sense together, before they are written.
    /// `known` are the harnesses of the registry, the person's own among them.
    pub fn validate(&self, known: &[Harness]) -> io::Result<()> {
        let harness = known.iter().find(|harness| harness.id == self.harness);
        if self.command.is_none() && harness.is_none() {
            return Err(invalid(format!(
                "unknown harness {:?}: see nightherd-botd harness list, or give a command",
                self.harness
            )));
        }
        let protocol = harness
            .filter(|_| self.command.is_none())
            .and_then(|harness| harness.structured.as_ref())
            .map(|s| s.protocol);
        match self.driver {
            Some(Driver::Structured) if self.command.is_some() => {
                return Err(invalid(
                    "a command runs in a terminal; with the driver acp it is run as an ACP agent",
                ));
            }
            Some(Driver::Structured) if protocol.is_none() => {
                return Err(invalid(format!(
                    "{} can only run in a terminal: nobody knows how else to speak to it",
                    self.harness
                )));
            }
            Some(Driver::Acp) if self.command.is_none() && protocol != Some(Protocol::Acp) => {
                return Err(invalid(format!(
                    "{} is no ACP agent; give a command that is one",
                    self.harness
                )));
            }
            _ => {}
        }
        if self.reply_tools && self.driver.is_some_and(Driver::structured) {
            return Err(invalid(
                "tools in answers are for a program in a terminal; without one it has the tools themselves",
            ));
        }
        // In a terminal only some are known to take such options.
        let told = self.command.is_some()
            || self.driver.is_some_and(Driver::structured)
            || CODING_AGENTS.contains(&self.harness.as_str());
        if self.autonomy.loose() && !told {
            return Err(invalid(format!(
                "nobody knows how {} is told that in a terminal; it asks as it does by itself",
                self.harness
            )));
        }
        self.validate_rest(known)
    }

    /// How a bot without a `driver` runs: without a terminal only when its harness
    /// was tried that way for real, and the person gave no command of their own.
    pub fn default_driver(&self, known: &[Harness]) -> Driver {
        let harness = known.iter().find(|harness| harness.id == self.harness);
        let tried = harness.is_some_and(|harness| {
            harness.structured.is_some() && harness.verified == Verification::Live
        });
        if tried && self.command.is_none() {
            Driver::Structured
        } else {
            Driver::Terminal
        }
    }

    /// Whether its answers and the daemon's tools reach it by themselves: in a
    /// session of the daemon's, or in a terminal by the hooks of claude and codex.
    pub fn integrated(&self) -> bool {
        match self.driver {
            Some(driver) if driver.structured() => true,
            _ => self.command.is_none() && is_known_harness(&self.harness),
        }
    }

    /// What is known of its program in a terminal: what the registry has for
    /// its harness. Of a command of the person's own nothing is known.
    pub fn terminal_among(&self, known: &[Harness]) -> harnesses::Terminal {
        let harness = known.iter().find(|harness| harness.id == self.harness);
        match (&self.command, harness) {
            (None, Some(harness)) => harness.terminal.clone(),
            _ => harnesses::Terminal::default(),
        }
    }

    /// The same for a job, which more programs can do.
    pub fn validate_job(&self) -> io::Result<()> {
        self.validate_rest(&harnesses::built_in())
    }

    /// The same among these harnesses: the person's own can do a job, too.
    pub fn validate_job_among(&self, known: &[Harness]) -> io::Result<()> {
        self.validate_rest(known)
    }

    fn validate_rest(&self, known: &[Harness]) -> io::Result<()> {
        own_id(&self.id)?;
        if self.name.trim().is_empty() || self.name.chars().any(char::is_control) {
            return Err(invalid("a bot needs a name of printable text"));
        }
        let program = self.command.as_ref().map(|command| command.first());
        if program.is_some_and(|program| program.is_none_or(|program| program.is_empty())) {
            return Err(invalid("command needs a program"));
        }
        self.argv_among(known)?;
        if self.command.is_some() && self.autonomy.loose() {
            return Err(invalid("a command has no levels of autonomy; it brings its own options"));
        }
        if self.about.as_ref().is_some_and(|about| about.chars().any(char::is_control) || about.chars().count() > MAX_ABOUT_CHARS) {
            return Err(invalid(format!("what a bot is for is one line of at most {MAX_ABOUT_CHARS} characters")));
        }
        if self.color.as_ref().is_some_and(|color| !is_color(color)) {
            return Err(invalid("a color is a word such as teal, or #rrggbb"));
        }
        if self.shape.as_ref().is_some_and(|shape| !is_word(shape)) {
            return Err(invalid("a shape is a word such as star"));
        }
        let dir = self.working_directory.as_ref();
        if let Some(dir) = dir.filter(|dir| !dir.is_absolute()) {
            return Err(invalid(format!(
                "working directory {} is not absolute",
                dir.display()
            )));
        }
        for (key, value) in &self.labels {
            if key.is_empty() || key.contains('=') || key.chars().any(char::is_control) {
                return Err(invalid(format!("invalid label name {key:?}")));
            }
            if value.is_empty() || value.chars().any(char::is_control) {
                return Err(invalid(format!("invalid value for label {key:?}")));
            }
            if RESERVED_LABELS.contains(&key.as_str()) {
                return Err(invalid(format!("label {key} belongs to the daemon")));
            }
        }
        Ok(())
    }

    /// What to run in a terminal, with the harnesses that come with the app.
    pub fn argv(&self) -> io::Result<Vec<String>> {
        self.argv_among(&harnesses::built_in())
    }

    /// What to run in a terminal. A custom `command` is used as is, so `model`
    /// only reaches the harnesses whose flags are known.
    pub fn argv_among(&self, known: &[Harness]) -> io::Result<Vec<String>> {
        if let Some(command) = &self.command {
            return Ok(command.clone());
        }
        let harness = known.iter().find(|harness| harness.id == self.harness);
        let mut argv = harness.map(|harness| harness.argv.clone()).ok_or_else(|| {
            invalid(format!(
                "unknown program {:?}: see nightherd-botd harness list, or give a command",
                self.harness
            ))
        })?;
        if let Some(model) = self
            .model
            .as_ref()
            .filter(|_| CODING_AGENTS.contains(&self.harness.as_str()))
        {
            argv.extend(["--model".into(), model.clone()]);
        }
        argv.extend(autonomy_args(&self.harness, self.autonomy).iter().map(|arg| arg.to_string()));
        Ok(argv)
    }

    /// Whether it does things without asking the person first, in a way that
    /// the daemon cannot take back for one turn: its harness decides by itself.
    /// A balanced bot is not among them. Without a terminal the daemon decides,
    /// and asks about everything in a turn that began outside; in a terminal
    /// its program asks as it does by itself.
    pub fn unasked(&self) -> bool {
        self.autonomy.loose() || self.argv().is_ok_and(|argv| approves_itself(&argv))
    }

    /// Whether a turn that somebody outside began can be held to asking the
    /// person about everything, whatever the bot does without asking
    /// otherwise. A bot that asks anyway can. One with `edits` or `auto` can
    /// in a session of the daemon's, which is opened with `ask` for such a
    /// turn (see `service::sessions`); in a terminal its program goes on as
    /// it was started, and one that was told to approve everything cannot
    /// be told otherwise for a turn.
    pub fn held_outside(&self) -> bool {
        let approves = self.argv().is_ok_and(|argv| approves_itself(&argv));
        !approves && (!self.autonomy.loose() || self.driver.is_some_and(Driver::structured))
    }

    /// How far it goes in a turn: as far as it does, but only to `ask` in
    /// one that somebody outside began, for a bot whose program would decide
    /// by itself.
    pub fn autonomy_in(&self, outside: bool) -> Autonomy {
        if outside && self.autonomy.loose() { Autonomy::Ask } else { self.autonomy }
    }

    /// Who looks at what it is about to do, for `bot.status` and the window:
    /// `daemon` (the safety review, see `review`), `tools_only` (a balanced bot
    /// in a terminal: its program's own commands are not reviewed, only the
    /// daemon's tools are), `harness` (its program decides, with `edits` and
    /// `auto`) or `person` (it asks about everything).
    pub fn reviewed_by(&self) -> &'static str {
        match (self.autonomy, self.driver) {
            (Autonomy::Ask, _) => "person",
            (Autonomy::Edits | Autonomy::Auto, _) => "harness",
            (Autonomy::Balanced, Some(driver)) if driver.structured() => "daemon",
            (Autonomy::Balanced, _) => "tools_only",
        }
    }
}

impl Autonomy {
    /// Whether the harness itself is told to ask less. Only the person says
    /// so, and such a bot works in a folder of its own.
    pub fn loose(self) -> bool {
        matches!(self, Autonomy::Edits | Autonomy::Auto)
    }
}

fn autonomy_args(harness: &str, autonomy: Autonomy) -> &'static [&'static str] {
    match (harness, autonomy) {
        (CLAUDE | GROK, Autonomy::Edits) => &["--permission-mode", "acceptEdits"],
        (CLAUDE | GROK, Autonomy::Auto) => &["--permission-mode", "auto"],
        (CODEX, Autonomy::Edits) => &["--sandbox", "workspace-write", "--ask-for-approval", "on-request"],
        (CODEX, Autonomy::Auto) => &["--approve-for-me"],
        _ => &[],
    }
}

fn is_color(color: &str) -> bool {
    match color.strip_prefix('#') {
        Some(hex) => hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => is_word(color),
    }
}

/// The name of something that only the app has a list of.
fn is_word(word: &str) -> bool {
    (1..=16).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_lowercase())
}

/// Whether it can be told to report its answers by itself from a terminal.
pub fn is_known_harness(harness: &str) -> bool {
    [CLAUDE, CODEX].contains(&harness)
}

/// The names mentions use are no bot's: its messages would pass for the person's.
fn own_id(id: &str) -> io::Result<()> {
    validate_bot_id(id)?;
    if [mentions::USER, mentions::EVERYONE].contains(&id) {
        return Err(invalid(format!("a bot cannot be called {id:?}")));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::BotHome;

    fn known() -> Vec<Harness> {
        harnesses::built_in()
    }

    #[test]
    fn config_round_trips_json() {
        let mut config = BotConfig::new("demo", "Demo").unwrap();
        config.harness = "codex".into();
        config.model = Some("gpt".into());
        config.labels.insert("team".into(), "core".into());
        config.created_at = Some("2026-12-22T00:00:00.000Z".into());
        let json = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<BotConfig>(&json).unwrap(), config);
    }

    #[test]
    fn manifest_save_and_load_from_bot_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::from_vars(Some(tmp.path().to_path_buf()), None, None, None).unwrap();
        let paths = home.bot("demo").unwrap();
        let manifest = BotManifest::new("demo", "Demo Bot").unwrap();
        manifest.write_into(&paths).unwrap();
        assert_eq!(BotManifest::load(&paths.manifest).unwrap(), manifest);
        assert!(paths.skills.is_dir());
    }

    #[test]
    fn phase_0_files_load_with_defaults_and_unknown_fields_survive() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bot.json");
        fs::write(
            &path,
            r#"{"id":"demo","name":"Demo","created_at":"2026-12-22T00:00:00Z","room":"lobby"}"#,
        )
        .unwrap();
        let config = BotConfig::load(&path).unwrap();
        assert_eq!(config.version, CONFIG_VERSION);
        assert_eq!(config.harness, DEFAULT_HARNESS);
        assert_eq!(config.created_at.as_deref(), Some("2026-12-22T00:00:00Z"));
        config.validate(&known()).unwrap();
        config.save(&path).unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], CONFIG_VERSION);
        assert_eq!(saved["room"], "lobby");
    }

    #[test]
    fn newer_versions_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bot.json");
        fs::write(&path, r#"{"version":99,"id":"demo","name":"Demo"}"#).unwrap();
        let error = BotConfig::load(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("version 99"), "{error}");
    }

    #[test]
    fn argv_follows_the_harness_unless_a_command_is_given() {
        let mut config = BotConfig::new("demo", "Demo").unwrap();
        config.model = Some("opus".into());
        assert_eq!(config.argv().unwrap(), ["claude", "--model", "opus"]);
        config.harness = "codex".into();
        assert_eq!(
            config.argv().unwrap(),
            ["codex", "--no-daemon", "--model", "opus"]
        );
        config.harness = "mine".into();
        assert!(config.validate(&known()).is_err());
        config.command = Some(vec!["my-agent".into(), "--fast".into()]);
        config.validate(&known()).unwrap();
        assert_eq!(config.argv().unwrap(), ["my-agent", "--fast"]);
    }

    #[test]
    fn a_new_bot_is_balanced_and_an_old_file_says_what_it_was() {
        let config = BotConfig::new("demo", "Demo").unwrap();
        assert_eq!(config.autonomy, Autonomy::Balanced);
        assert!(config.autonomy_settled && !config.unasked());
        // Nothing is added to what its program is started with: in a terminal it asks as it does by itself.
        assert_eq!(config.argv().unwrap(), ["claude"]);
        assert_eq!(config.reviewed_by(), "tools_only");
        let structured = BotConfig { driver: Some(Driver::Structured), ..config.clone() };
        assert_eq!(structured.reviewed_by(), "daemon");
        // It fits every program, also one of the person's own.
        let known = known();
        for harness in &known {
            let config = BotConfig { harness: harness.id.clone(), ..config.clone() };
            config.validate(&known).unwrap();
        }
        let own = BotConfig { command: Some(vec!["my-agent".into()]), ..config.clone() };
        own.validate(&known).unwrap();
        // A file from before balanced: its `ask` was only the default then, and is not settled.
        let old: BotConfig = serde_json::from_str(r#"{"id":"demo","name":"Demo","autonomy":"ask"}"#).unwrap();
        assert_eq!((old.autonomy, old.autonomy_settled), (Autonomy::Ask, false));
        assert_eq!(old.reviewed_by(), "person");
        assert!(!serde_json::to_string(&old).unwrap().contains("autonomy_settled"));
        assert!(serde_json::to_string(&config).unwrap().contains(r#""autonomy":"balanced","autonomy_settled":true"#));
    }

    #[test]
    fn autonomy_is_said_in_the_harnesses_own_options() {
        let mut config = BotConfig::new("demo", "Demo").unwrap();
        let all = |config: &BotConfig| config.argv().unwrap()[1..].join(" ");
        config.autonomy = Autonomy::Edits;
        assert_eq!(all(&config), "--permission-mode acceptEdits");
        config.autonomy = Autonomy::Auto;
        assert_eq!(all(&config), "--permission-mode auto");
        assert!(!approves_itself(&config.argv().unwrap()));
        config.harness = "codex".into();
        assert_eq!(all(&config), "--no-daemon --approve-for-me");
        config.autonomy = Autonomy::Edits;
        assert_eq!(all(&config), "--no-daemon --sandbox workspace-write --ask-for-approval on-request");
        assert!(!approves_itself(&config.argv().unwrap()));
        config.validate(&known()).unwrap();
        config.harness = "grok".into();
        assert_eq!(all(&config), "--permission-mode acceptEdits");
        config.validate(&known()).unwrap();
        // Nobody knows the options of the others in a terminal. Their own protocol has a way.
        config.harness = "opencode".into();
        assert!(config.validate(&known()).is_err());
        config.driver = Some(Driver::Structured);
        config.validate(&known()).unwrap();
        config.driver = None;
        // Nobody knows how a program of the person's own is told.
        config.command = Some(vec!["my-agent".into()]);
        assert!(config.validate(&known()).is_err());
        config.autonomy = Autonomy::Ask;
        config.validate(&known()).unwrap();
    }

    #[test]
    fn bad_settings_are_rejected() {
        let good = BotConfig::new("demo", "Demo").unwrap();
        let bad: [fn(&mut BotConfig); 12] = [
            |c| c.name = " ".into(),
            |c| c.command = Some(vec![]),
            |c| c.working_directory = Some("relative/dir".into()),
            |c| drop(c.labels.insert("herdr.bot".into(), "other".into())),
            |c| drop(c.labels.insert("a=b".into(), "c".into())),
            |c| drop(c.labels.insert("a".into(), "".into())),
            |c| c.about = Some("two\nlines".into()),
            |c| c.color = Some("Teal;".into()),
            |c| c.color = Some("#12345".into()),
            |c| c.shape = Some("".into()),
            |c| c.shape = Some("../star".into()),
            |c| c.shape = Some("#c24f84".into()),
        ];
        for (i, change) in bad.iter().enumerate() {
            let mut config = good.clone();
            change(&mut config);
            assert!(config.validate(&known()).is_err(), "case {i}");
        }
    }

    #[test]
    fn every_harness_of_the_registry_can_be_a_bot() {
        let mut known = known();
        let mut config = BotConfig::new("demo", "Demo").unwrap();
        for harness in &known {
            config.harness = harness.id.clone();
            config.validate(&known).unwrap();
            assert_eq!(config.argv_among(&known).unwrap(), harness.argv);
        }
        // Also one of the person's own.
        config.harness = "mine".into();
        assert!(config.validate(&known).is_err());
        known.push(Harness {
            id: "mine".into(),
            name: "Mine".into(),
            argv: vec!["my-agent".into()],
            built_in: false,
            ..known[0].clone()
        });
        config.validate(&known).unwrap();
        assert_eq!(config.argv_among(&known).unwrap(), ["my-agent"]);
        assert!(config.argv().is_err());
    }

    #[test]
    fn a_driver_has_to_fit_the_harness() {
        let known = known();
        let mut config = BotConfig::new("demo", "Demo").unwrap();
        let mut fits = |harness: &str, command: Option<&[&str]>, driver: Driver| {
            config.harness = harness.into();
            config.command =
                command.map(|command| command.iter().map(|arg| arg.to_string()).collect());
            config.driver = Some(driver);
            config.validate(&known).is_ok()
        };
        assert!(fits("claude", None, Driver::Structured) && fits("claude", None, Driver::Terminal));
        // It speaks another protocol.
        assert!(!fits("claude", None, Driver::Acp) && fits("opencode", None, Driver::Acp));
        // Nobody knows how to run it without a terminal.
        assert!(!fits("amp", None, Driver::Structured) && fits("amp", None, Driver::Terminal));
        // A command is an ACP agent only when the person says so.
        assert!(
            fits("mine", Some(&["my-agent", "acp"]), Driver::Acp)
                && fits("mine", Some(&["my-agent"]), Driver::Terminal)
        );
        assert!(!fits("mine", Some(&["my-agent"]), Driver::Structured));
    }

    #[test]
    fn without_a_driver_only_what_was_tried_for_real_leaves_the_terminal() {
        let known = known();
        let mut config = BotConfig::new("demo", "Demo").unwrap();
        assert_eq!(config.default_driver(&known), Driver::Structured);
        assert!(config.integrated());
        for harness in ["codex", "opencode", "grok", "amp", "gone"] {
            config.harness = harness.into();
            assert_eq!(config.default_driver(&known), Driver::Terminal, "{harness}");
        }
        assert!(!config.integrated());
        config.harness = "claude".into();
        config.command = Some(vec!["claude".into(), "--verbose".into()]);
        assert_eq!(config.default_driver(&known), Driver::Terminal);
        // Old files have none, and none is written for them.
        let old: BotConfig = serde_json::from_str(r#"{"id":"demo","name":"Demo"}"#).unwrap();
        assert_eq!(old.driver, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("driver"));
        config.driver = Some(Driver::Acp);
        assert!(
            serde_json::to_string(&config)
                .unwrap()
                .contains(r#""driver":"acp""#)
        );
    }
}
