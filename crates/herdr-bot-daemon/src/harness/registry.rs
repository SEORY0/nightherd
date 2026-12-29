//! Which harnesses there are and how each is run: the desktop app's programs that
//! can be started (`defaults/programs.json`), and what the person adds in
//! `.shared/harnesses/<id>.json`.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

use super::HarnessAdapter;
use super::acp::AcpAdapter;
use super::claude::ClaudeAdapter;
use super::codex::CodexAdapter;
use crate::paths::{BotHome, validate_bot_id};
use crate::registry::Problem;

/// Stands for the handle of the session in [`Terminal::resume_args`].
pub const SESSION: &str = "{session}";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Harness {
    pub id: String,
    pub name: String,
    /// What runs it in a terminal.
    pub argv: Vec<String>,
    /// How it runs without one.
    pub structured: Option<Structured>,
    pub verified: Verification,
    pub terminal: Terminal,
    /// Comes with the app.
    pub built_in: bool,
}

/// A protocol to run it by, and the command that speaks it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Structured {
    pub protocol: Protocol,
    pub argv: Vec<String>,
    /// ACP: ways to sign in that need nobody, the preferred one first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sign_in: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    ClaudeStreamJson,
    CodexAppServer,
    Acp,
}

/// How far its adapter was tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verification {
    /// Real turns with a real account.
    Live,
    /// The real program, without an account.
    ProtocolOnly,
    /// Only against a stand-in that behaves as its documentation says.
    Simulated,
    Unverified,
}

/// What is known of it in a terminal. What is not known is left out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Terminal {
    /// Keys that stop its work, as `hc` names them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stop_keys: Vec<String>,
    /// Arguments that go on with a session, with [`SESSION`] for its handle.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resume_args: Vec<String>,
    /// A regular expression that matches a line of the screen once the program
    /// takes messages, such as its prompt (`^> $`). `^` and `$` are the ends
    /// of a line. Without it, a program that reports no status is taken for
    /// ready when its screen stands still.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<String>,
    /// The option that names a file with MCP servers, as
    /// `{"mcpServers": {<name>: {"command", "args"}}}`. With it the bot has
    /// the daemon's tools by MCP in a terminal, too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_config_option: Option<String>,
    /// It takes in what is written to it while it works.
    pub steer_while_working: bool,
    /// Keys that answer what it asks before it uses a tool. Only named for a
    /// harness where they were tried: the person's word in their own file,
    /// and none of the built-in ones so far.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_keys: Option<ApprovalKeys>,
    /// How it can be made to report its answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_hook: Option<ReplyHook>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalKeys {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

/// Whose way of reporting it has; see `replies::launch_args`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyHook {
    Claude,
    Codex,
}

impl Harness {
    /// What runs it without a terminal, if anything does.
    pub fn adapter(&self) -> Option<Box<dyn HarnessAdapter>> {
        let structured = self.structured.as_ref()?;
        Some(match structured.protocol {
            Protocol::ClaudeStreamJson => Box::new(ClaudeAdapter),
            Protocol::CodexAppServer => Box::new(CodexAdapter),
            Protocol::Acp => Box::new(AcpAdapter {
                sign_in: structured.sign_in.clone(),
            }),
        })
    }

    fn new(id: &str, name: &str, argv: &[&str]) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            argv: strings(argv),
            structured: None,
            verified: Verification::Unverified,
            terminal: Terminal::default(),
            built_in: true,
        }
    }

    fn speaks(mut self, protocol: Protocol, argv: &[&str]) -> Self {
        self.structured = Some(Structured {
            protocol,
            argv: strings(argv),
            sign_in: Vec::new(),
        });
        self
    }

    fn acp(self, argv: &[&str]) -> Self {
        self.speaks(Protocol::Acp, argv)
    }

    fn signs_in_with(mut self, methods: &[&str]) -> Self {
        if let Some(structured) = &mut self.structured {
            structured.sign_in = strings(methods);
        }
        self
    }

    fn verified(mut self, how: Verification) -> Self {
        self.verified = how;
        self
    }

    fn terminal(mut self, terminal: Terminal) -> Self {
        self.terminal = terminal;
        self
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// In the order of `programs.json`, and with its ids, names and commands.
pub fn built_in() -> Vec<Harness> {
    use Verification::*;
    vec![
        Harness::new("claude", "Claude Code", &["claude"])
            .speaks(Protocol::ClaudeStreamJson, &["claude"])
            .verified(Live)
            .terminal(Terminal {
                stop_keys: strings(&["esc"]),
                resume_args: strings(&["--resume", SESSION]),
                mcp_config_option: Some("--mcp-config".into()),
                // What is typed while it writes waits there for the end of its
                // turn, as its structured adapter showed. So its work is
                // stopped for the person's message, as in a session.
                steer_while_working: false,
                reply_hook: Some(ReplyHook::Claude),
                ..Terminal::default()
            }),
        Harness::new("codex", "Codex", &["codex", "--no-daemon"])
            .speaks(Protocol::CodexAppServer, &["codex", "app-server"])
            .verified(ProtocolOnly)
            .terminal(Terminal {
                stop_keys: strings(&["esc"]),
                resume_args: strings(&["resume", SESSION]),
                steer_while_working: true,
                reply_hook: Some(ReplyHook::Codex),
                ..Terminal::default()
            }),
        Harness::new("pi", "Pi", &["pi"]),
        Harness::new("pig", "PiG", &["pig"]),
        Harness::new("opencode", "OpenCode", &["opencode"])
            .acp(&["opencode", "acp"])
            .verified(ProtocolOnly)
            .terminal(Terminal {
                resume_args: strings(&["--session", SESSION]),
                ..Terminal::default()
            }),
        Harness::new("cursor", "Cursor", &["agent"]).acp(&["agent", "acp"]),
        Harness::new("copilot", "Copilot", &["copilot"]).acp(&["copilot", "--acp", "--stdio"]),
        Harness::new("amp", "Amp", &["amp"]),
        // Without a sign-in it opens no session, also when it has a login already.
        Harness::new("grok", "Grok", &["grok"])
            .acp(&["grok", "agent", "stdio"])
            .signs_in_with(&["cached_token", "xai.api_key"])
            .verified(Simulated),
        Harness::new("dsh-tui", "DeepSeek Harness", &["dsh-tui"]),
        Harness::new("goose", "goose", &["goose"]).acp(&["goose", "acp"]),
        Harness::new("antigravity", "Antigravity", &["agy"]),
        Harness::new("kimi", "Kimi", &["kimi"]).acp(&["kimi", "acp"]),
        Harness::new("kiro", "Kiro", &["kiro-cli"]).acp(&["kiro-cli", "acp"]),
        Harness::new("hermes", "Hermes", &["hermes"]).acp(&["hermes", "acp"]),
        Harness::new("qoder", "Qoder", &["qodercli"]).acp(&["qodercli", "--acp"]),
        Harness::new("crush", "Crush", &["crush"]),
        Harness::new("gemini", "Gemini", &["gemini"])
            .acp(&["gemini", "--acp"])
            .verified(ProtocolOnly),
        Harness::new("omp", "oh-my-pi", &["omp"]),
    ]
}

/// The built-in harnesses, then the person's by id, and the files that cannot be
/// used: one bad file never hides the others.
pub fn list(home: &BotHome) -> io::Result<(Vec<Harness>, Vec<Problem>)> {
    let entries = match fs::read_dir(home.harness_dir()) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((built_in(), Vec::new())),
        entries => entries?,
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        ids.extend(name.strip_suffix(".json").map(str::to_owned));
    }
    ids.sort();
    let (mut harnesses, mut problems) = (built_in(), Vec::new());
    for id in ids {
        match load(&home.harness_dir().join(format!("{id}.json")), &id) {
            Ok(harness) => harnesses.push(harness),
            Err(error) => problems.push(Problem { id, error }),
        }
    }
    Ok((harnesses, problems))
}

/// What the person's file says of a harness. Its id is the file's name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Added {
    name: Option<String>,
    argv: Vec<String>,
    structured: Option<Structured>,
    #[serde(default)]
    terminal: Terminal,
}

fn load(path: &Path, id: &str) -> Result<Harness, String> {
    if validate_bot_id(id).is_err() {
        return Err("the file's name has to be an id: letters, digits, '-' and '_'".into());
    }
    // Also in other letters: on some systems that would be the same file.
    if built_in().iter().any(|h| h.id.eq_ignore_ascii_case(id)) {
        return Err("this harness comes with the app; use another name".into());
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let added: Added = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    check_command("argv", &added.argv)?;
    if let Some(structured) = &added.structured {
        check_command("structured.argv", &structured.argv)?;
    }
    check_terminal(&added.terminal)?;
    let name = added.name.unwrap_or_else(|| id.into());
    if name.trim().is_empty() || name.len() > 100 || name.contains(char::is_control) {
        return Err("name has to be one short line".into());
    }
    Ok(Harness {
        id: id.into(),
        name,
        argv: added.argv,
        structured: added.structured,
        verified: Verification::Unverified,
        terminal: added.terminal,
        built_in: false,
    })
}

fn check_command(what: &str, argv: &[String]) -> Result<(), String> {
    if argv.first().is_none_or(|program| program.trim().is_empty()) {
        return Err(format!("{what} has to begin with a program"));
    }
    if argv.iter().any(|arg| arg.contains('\0')) {
        return Err(format!("{what} has a character that no command can have"));
    }
    Ok(())
}

fn check_terminal(terminal: &Terminal) -> Result<(), String> {
    let mut keys: Vec<_> = terminal.stop_keys.iter().collect();
    if let Some(approval) = &terminal.approval_keys {
        if approval.allow.is_empty() || approval.deny.is_empty() {
            return Err("terminal.approval_keys needs keys for both answers".into());
        }
        keys.extend(approval.allow.iter().chain(&approval.deny));
    }
    let odd = |key: &&String| key.is_empty() || !key.chars().all(|c| c.is_ascii_graphic());
    if let Some(key) = keys.into_iter().find(odd) {
        return Err(format!("{key:?} is no key"));
    }
    let resume = &terminal.resume_args;
    if !resume.is_empty() && !resume.iter().any(|arg| arg.contains(SESSION)) {
        return Err(format!("terminal.resume_args needs {SESSION} in it"));
    }
    if let Some(ready) = &terminal.ready {
        regex::Regex::new(ready).map_err(|e| format!("terminal.ready: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn built_in_harnesses_are_the_programs_of_the_app() {
        let programs: Value =
            serde_json::from_str(include_str!("../../../../defaults/programs.json")).unwrap();
        let programs = programs["programs"].as_object().unwrap();
        let mut expected: Vec<_> = programs
            .iter()
            .filter(|(_, program)| program["run"].is_array())
            .map(|(id, program)| (id.clone(), program["name"].clone(), program["run"].clone()))
            .collect();
        let mut ours: Vec<_> = built_in()
            .into_iter()
            .map(|h| (h.id, h.name.into(), h.argv.into()))
            .collect();
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        ours.sort_by(|a: &(String, Value, Value), b| a.0.cmp(&b.0));
        assert_eq!(ours, expected);
    }

    #[test]
    fn only_a_harness_with_an_adapter_claims_to_be_tried() {
        for harness in built_in() {
            let tried = harness.verified != Verification::Unverified;
            assert!(harness.adapter().is_some() || !tried, "{}", harness.id);
            check_terminal(&harness.terminal).unwrap();
        }
    }

    #[test]
    fn the_person_adds_harnesses_and_hears_of_bad_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let built_in = built_in().len();
        assert_eq!(list(&home).unwrap().0.len(), built_in);

        let dir = home.harness_dir();
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| fs::write(dir.join(name), text).unwrap();
        write("plain.json", r#"{"argv":["my-agent"]}"#);
        write(
            "full.json",
            r#"{"name":"Full","argv":["full"],
                "structured":{"protocol":"acp","argv":["full","acp"],"sign_in":["token"]},
                "terminal":{"stop_keys":["esc","ctrl+c"],"resume_args":["-r","{session}"],"ready":"^> ",
                    "mcp_config_option":"--mcp","steer_while_working":true,
                    "approval_keys":{"allow":["y"],"deny":["n"]},"reply_hook":"claude"}}"#,
        );
        write("notes.txt", "not one");
        let bad = [
            ("Claude", r#"{"argv":["x"]}"#),
            ("a b", r#"{"argv":["x"]}"#),
            ("empty", r#"{"argv":[]}"#),
            ("hook", r#"{"argv":["x"],"terminal":{"reply_hook":"rm"}}"#),
            (
                "key",
                r#"{"argv":["x"],"terminal":{"stop_keys":["e s c"]}}"#,
            ),
            ("live", r#"{"argv":["x"],"verified":"live"}"#),
            (
                "proto",
                r#"{"argv":["x"],"structured":{"protocol":"other","argv":["x"]}}"#,
            ),
            ("ready", r#"{"argv":["x"],"terminal":{"ready":"("}}"#),
            (
                "resume",
                r#"{"argv":["x"],"terminal":{"resume_args":["-c"]}}"#,
            ),
            ("text", "nonsense"),
        ];
        for (id, text) in bad {
            write(&format!("{id}.json"), text);
        }

        let (harnesses, problems) = list(&home).unwrap();
        let [full, plain] = &harnesses[built_in..] else {
            panic!("{harnesses:?}")
        };
        assert_eq!((full.name.as_str(), plain.name.as_str()), ("Full", "plain"));
        assert_eq!(full.verified, Verification::Unverified);
        assert!(!full.built_in && full.adapter().is_some() && plain.adapter().is_none());
        assert_eq!(full.terminal.reply_hook, Some(ReplyHook::Claude));
        let mut told: Vec<_> = problems.iter().map(|p| p.id.as_str()).collect();
        let mut expected = bad.map(|(id, _)| id);
        told.sort();
        expected.sort();
        assert_eq!(told, expected);
    }
}
