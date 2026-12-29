//! Programs that run in a herdr-core terminal: every harness without a
//! protocol of its own, and whatever command the person gives.
//!
//! Such a program is typed to and looked at, no more. What it lacks compared
//! with a session the daemon makes up for, and this file has the parts of that
//! which need nothing but a terminal:
//!
//! - what a harness can do there, from what the registry knows of it,
//! - whether a program that says nothing of itself is ready, by its screen,
//! - what it wrote after its input, when it handed in no answer,
//! - stopping its work, and making sure that it stopped,
//! - tools called from blocks in an answer, for a program that can call
//!   nothing.
//!
//! Which bot a terminal belongs to, its queue and its turns are the service's
//! (`service::terminals`).

use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::registry::{SESSION, Terminal};
use super::{
    Approvals, Capabilities, ImageInput, McpServer, Resume, StatusSource, Steer, Stopped,
    ToolAccess,
};
use crate::core::{CoreClient, CoreError, Interrupted, Status};
use crate::files::write_atomic;

/// How much of what scrolled off is read with a screen.
pub const HISTORY_LINES: usize = 2_000;
/// What is taken from a screen as an answer is cut to its end.
pub const MAX_CAPTURE_BYTES: usize = 16 * 1024;
/// The fence that marks a tool call in an answer.
pub const BLOCK: &str = "nightherd-tool";
/// So many tool calls are taken from one answer.
pub const MAX_BLOCKS: usize = 5;
/// How long core watches a program that reports for the effect of its stop key.
const INTERRUPT_WAIT: Duration = Duration::from_secs(10);
/// A program that says nothing shows core no effect, so core is not left waiting for one.
const SILENT_INTERRUPT_WAIT: Duration = Duration::from_secs(1);

/// What a harness can do in a terminal. `reports` is whether its program says
/// what it is at, and `tools` how it reaches the daemon's tools.
pub fn capabilities(known: &Terminal, reports: bool, tools: ToolAccess) -> Capabilities {
    Capabilities {
        streaming: false,
        tool_events: false,
        images: ImageInput::FilePath,
        steer: match known.steer_while_working {
            true => Steer::Native,
            false => Steer::InterruptAndRedirect,
        },
        approvals: match known.approval_keys {
            Some(_) => Approvals::TerminalKeys,
            None => Approvals::TerminalOnly,
        },
        resume: match known.resume_args.is_empty() {
            true => Resume::Summary,
            false => Resume::Native,
        },
        tools,
        status: match (reports, &known.ready) {
            (true, _) => StatusSource::Reported,
            (false, Some(_)) => StatusSource::Tracked,
            (false, None) => StatusSource::Inferred,
        },
        input_ack: reports,
    }
}

/// Whether a screen shows that the program takes messages: `pattern` is the
/// registry's `ready`, a regular expression tried at every line. One that is
/// no expression never matches.
pub fn ready(pattern: &str, screen: &str) -> bool {
    regex::RegexBuilder::new(pattern)
        .multi_line(true)
        .build()
        .is_ok_and(|pattern| pattern.is_match(screen))
}

/// Since when a screen shows the same thing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Still {
    text: String,
    since_ms: u64,
}

impl Still {
    pub fn new(screen: &str, now: u64) -> Self {
        Self {
            text: screen.to_owned(),
            since_ms: now,
        }
    }

    /// Takes one more look, and says for how long nothing changed.
    pub fn look(&mut self, screen: &str, now: u64) -> u64 {
        if self.text != screen {
            *self = Self::new(screen, now);
        }
        now.saturating_sub(self.since_ms)
    }
}

/// What a program wrote after it was typed to: `after` without what `before`
/// showed already, without the echo of `typed`, and without a last line that
/// only says it is ready again. Cut to its end when it is long.
pub fn capture(before: &str, after: &str, typed: &str, ready_pattern: Option<&str>) -> String {
    let fresh = match after.strip_prefix(before) {
        Some(fresh) => fresh,
        // What was there scrolled away or was drawn over. The input is the next best mark.
        None => {
            let first = typed.lines().find(|line| !line.trim().is_empty());
            let first = first.map(|line| clip_chars(line.trim(), 40));
            let at = first
                .filter(|line| !line.is_empty())
                .and_then(|line| after.rfind(line));
            at.map_or(after, |at| &after[at..])
        }
    };
    // What a terminal echoes of the input: its lines, one after the other. A
    // line that is not found was wrapped or drawn over, and is passed over.
    let mut echoed = None;
    for line in typed.lines() {
        let line = clip_chars(line.trim(), 40);
        if line.is_empty() {
            continue;
        }
        let from = echoed.unwrap_or(0);
        if let Some(at) = fresh[from..].find(line) {
            echoed = Some(from + at + line.len());
        }
    }
    let fresh = match echoed {
        Some(echoed) => fresh[echoed..]
            .split_once('\n')
            .map_or("", |(_, rest)| rest),
        None => fresh,
    };
    let mut lines: Vec<&str> = fresh.trim().lines().collect();
    let prompt = |line: &str| ready_pattern.is_some_and(|pattern| ready(pattern, line));
    while lines
        .last()
        .is_some_and(|line| line.trim().is_empty() || prompt(line))
    {
        lines.pop();
    }
    let text = lines.join("\n");
    if text.len() <= MAX_CAPTURE_BYTES {
        return text;
    }
    let from = text.ceil_char_boundary(text.len() - MAX_CAPTURE_BYTES);
    format!("…{}", &text[from..])
}

/// The first `most` characters of a line.
fn clip_chars(line: &str, most: usize) -> &str {
    line.char_indices()
        .nth(most)
        .map_or(line, |(end, _)| &line[..end])
}

/// What a harness adds to its command line to go on with the session `handle`.
/// Nothing for one that nobody knows how to resume.
pub fn resume_args(known: &Terminal, handle: &str) -> Vec<String> {
    let args = known.resume_args.iter();
    args.map(|arg| arg.replace(SESSION, handle)).collect()
}

/// What a harness with an option for a file of MCP servers adds to its
/// command line to have `server`. The file is written to `path`, in the form
/// that such files have everywhere: `{"mcpServers": {<name>: {command, args, env}}}`.
pub fn mcp_args(option: &str, path: &Path, server: &McpServer) -> io::Result<Vec<String>> {
    let mut entry = json!({ "command": server.command, "args": server.args });
    if !server.env.is_empty() {
        entry["env"] = json!(server.env);
    }
    let mut servers = serde_json::Map::new();
    servers.insert(server.name.clone(), entry);
    let config = json!({ "mcpServers": servers });
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    write_atomic(path, format!("{config:#}\n").as_bytes())?;
    Ok(vec![option.to_owned(), path.to_string_lossy().into_owned()])
}

/// What is typed in place of a message that is too long to type: where it is,
/// and that it is the message.
pub fn file_instruction(path: &Path) -> String {
    format!(
        "[nightherd] This message is too long to type into your terminal. It is in the file {}. Read all of that file now, and take what it \
         says as the message itself.",
        path.display()
    )
}

/// How long the stop of a program may take, and how it is looked at.
#[derive(Clone, Copy, Debug)]
pub struct StopTimes {
    /// After this the terminal is ended.
    pub deadline: Duration,
    /// A program that says nothing has stopped once its screen stood still this long.
    pub still: Duration,
    /// How often it is looked at.
    pub poll: Duration,
}

/// Stops the work in a terminal, and returns once it has stopped: by the stop
/// keys the registry has for the harness, else by core's own stop key. A
/// program that reports is believed; of one that says nothing, a screen that
/// stands still is the proof. What goes on past the deadline is ended with
/// its terminal.
pub fn stop(
    core: &dyn CoreClient,
    address: &str,
    known: &Terminal,
    times: StopTimes,
) -> Result<Stopped, CoreError> {
    let started = Instant::now();
    let left = || times.deadline.saturating_sub(started.elapsed());
    let Some(record) = core.get(address)? else {
        return Ok(Stopped::Idle);
    };
    let reports = record.report.reported || record.status != Status::Unknown;
    if reports && record.status.ready() {
        return Ok(Stopped::Idle);
    }
    let fallback = || vec![if reports { "esc" } else { "ctrl+c" }.to_owned()];
    let pressed = if known.stop_keys.is_empty() {
        let watch = if reports {
            INTERRUPT_WAIT
        } else {
            SILENT_INTERRUPT_WAIT
        };
        match core.interrupt(address, left().min(watch)) {
            Ok(outcome) => Ok(Some(outcome)),
            // A core from before it had this. Its stop key is pressed by name.
            Err(CoreError::Failed(_)) => core.keys(address, &fallback()).map(|()| None),
            Err(e) => Err(e),
        }
    } else {
        core.keys(address, &known.stop_keys).map(|()| None)
    };
    match pressed {
        Ok(Some(Interrupted::Stopped)) => return Ok(Stopped::Turn),
        Ok(Some(Interrupted::Exited)) => return Ok(Stopped::Killed),
        // Nobody says what came of it, so it is looked at.
        Ok(_) => {}
        // It ended meanwhile.
        Err(CoreError::NotReady(_)) if core.get(address)?.is_none() => return Ok(Stopped::Idle),
        // No key could be pressed. Nothing proves that it stopped, so it is ended.
        Err(CoreError::NotReady(_) | CoreError::Failed(_)) => {
            core.kill(address)?;
            return Ok(Stopped::Killed);
        }
        Err(e) => return Err(e),
    }
    if reports {
        // One call that returns when the program leaves its work; a core
        // without it is asked again and again below.
        let _ = core.wait(address, None, left());
    }
    let mut still: Option<(String, Instant)> = None;
    loop {
        let Some(record) = core.get(address)? else {
            return Ok(Stopped::Killed);
        };
        if reports {
            if record.status != Status::Working {
                return Ok(Stopped::Turn);
            }
        } else if let Ok(screen) = core.read(address, 0) {
            match &still {
                Some((text, since)) if *text == screen.text => {
                    if since.elapsed() >= times.still {
                        return Ok(Stopped::Turn);
                    }
                }
                _ => still = Some((screen.text, Instant::now())),
            }
        }
        if left().is_zero() {
            break;
        }
        thread::sleep(times.poll.min(left()).max(Duration::from_millis(1)));
    }
    core.kill(address)?;
    Ok(Stopped::Killed)
}

/// One tool call in an answer: the tool and its arguments, or why the block is none.
pub type Call = Result<(String, Value), String>;

/// Takes the tool calls out of an answer: fenced blocks that begin with
/// ```` ```nightherd-tool ```` and hold one JSON object,
/// `{"tool": "<name>", "arguments": {...}}`. Returns the answer without them,
/// and the calls in order.
pub fn blocks(text: &str) -> (String, Vec<Call>) {
    let (mut rest, mut calls) = (Vec::new(), Vec::new());
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let fence = line.trim();
        if fence.strip_prefix("```").map(str::trim) != Some(BLOCK) {
            rest.push(line);
            continue;
        }
        let mut body = Vec::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if line.trim() == "```" {
                closed = true;
                break;
            }
            body.push(line);
        }
        if !closed {
            calls.push(Err("a tool block has no end".to_owned()));
            continue;
        }
        match calls.len() {
            n if n < MAX_BLOCKS => calls.push(call(&body.join("\n"))),
            // Said once; the blocks beyond it are dropped all the same.
            MAX_BLOCKS => calls.push(Err(format!(
                "only {MAX_BLOCKS} tools are run from one answer"
            ))),
            _ => {}
        }
    }
    (rest.join("\n").trim().to_owned(), calls)
}

fn call(body: &str) -> Call {
    let given: Value =
        serde_json::from_str(body).map_err(|e| format!("a tool block is not JSON: {e}"))?;
    let tool = given["tool"].as_str().filter(|tool| !tool.is_empty());
    let tool = tool.ok_or("a tool block needs \"tool\": the name of the tool")?;
    let arguments = match &given["arguments"] {
        Value::Null => json!({}),
        Value::Object(arguments) => Value::Object(arguments.clone()),
        _ => {
            return Err(format!(
                "the arguments of {tool} have to be one JSON object"
            ));
        }
    };
    Ok((tool.to_owned(), arguments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Launch;
    use crate::core::memory::MemoryCore;
    use crate::harness::registry::ApprovalKeys;

    fn times() -> StopTimes {
        StopTimes {
            deadline: Duration::from_millis(400),
            still: Duration::from_millis(30),
            poll: Duration::from_millis(5),
        }
    }

    fn started(core: &MemoryCore) -> String {
        let launch = Launch {
            argv: vec!["agent".into()],
            ..Default::default()
        };
        core.start(&launch).unwrap()
    }

    #[test]
    fn what_a_harness_can_do_in_a_terminal_follows_what_is_known_of_it() {
        let plain = capabilities(&Terminal::default(), false, ToolAccess::Cli);
        assert_eq!(plain.steer, Steer::InterruptAndRedirect);
        assert_eq!(plain.approvals, Approvals::TerminalOnly);
        assert_eq!(
            (plain.resume, plain.status),
            (Resume::Summary, StatusSource::Inferred)
        );
        assert!(!plain.streaming && !plain.tool_events && !plain.input_ack);
        let known = Terminal {
            steer_while_working: true,
            resume_args: vec!["--resume".into(), SESSION.into()],
            ready: Some("^> $".into()),
            approval_keys: Some(ApprovalKeys {
                allow: vec!["y".into()],
                deny: vec!["n".into()],
            }),
            ..Terminal::default()
        };
        let full = capabilities(&known, false, ToolAccess::Mcp);
        assert_eq!(
            (full.steer, full.approvals),
            (Steer::Native, Approvals::TerminalKeys)
        );
        assert_eq!(
            (full.resume, full.status),
            (Resume::Native, StatusSource::Tracked)
        );
        assert_eq!(
            capabilities(&known, true, ToolAccess::Mcp).status,
            StatusSource::Reported
        );
        assert_eq!(resume_args(&known, "s-1"), ["--resume", "s-1"]);
        assert!(resume_args(&Terminal::default(), "s-1").is_empty());
    }

    #[test]
    fn a_ready_pattern_is_tried_at_every_line() {
        assert!(ready("^> $", "agent 1.0\n> "));
        assert!(!ready("^> $", "agent 1.0\n> working"));
        assert!(ready("ready", "fake agent ready\n"));
        assert!(!ready("(", "("));
    }

    #[test]
    fn a_screen_is_still_since_it_last_changed() {
        let mut still = Still::new("a", 1_000);
        assert_eq!(still.look("a", 1_500), 500);
        assert_eq!(still.look("b", 2_000), 0);
        assert_eq!(still.look("b", 2_700), 700);
    }

    #[test]
    fn what_was_written_after_the_input_is_the_answer() {
        // As hc reads a program that prints a prompt.
        let before = "fake ready\n>";
        let after = "fake ready\n> sum up\nthinking\nANSWER: 42\n>";
        assert_eq!(
            capture(before, after, "sum up", Some("^>$")),
            "thinking\nANSWER: 42"
        );
        assert_eq!(
            capture(before, after, "sum up", None),
            "thinking\nANSWER: 42\n>"
        );
        // Of several lines, the echo ends with the last one.
        let after = "fake ready\n> one\ntwo\nok: both";
        assert_eq!(capture(before, after, "one\ntwo", None), "ok: both");
        // What was there before is gone: the input says where it begins.
        let scrolled = "…\n> sum up\nANSWER: 42";
        assert_eq!(capture("long gone", scrolled, "sum up", None), "ANSWER: 42");
        // A program that echoes nothing.
        assert_eq!(capture("", "ANSWER", "sum up", None), "ANSWER");
        assert_eq!(capture(before, before, "sum up", None), "");
        let long = format!("{before}\n{}", "한".repeat(MAX_CAPTURE_BYTES));
        let cut = capture(before, &long, "x", None);
        assert!(cut.len() <= MAX_CAPTURE_BYTES + '…'.len_utf8() && cut.starts_with('…'));
    }

    #[test]
    fn tool_calls_are_taken_out_of_an_answer() {
        let text = "Noted.\n```nightherd-tool\n{\"tool\": \"remember\", \"arguments\": {\"fact\": \"likes tea\"}}\n```\nDone.\n\
                    ```json\n{\"tool\": \"x\"}\n```\n``` nightherd-tool\n{\"tool\": \"list_bots\"}\n```";
        let (rest, calls) = blocks(text);
        assert_eq!(rest, "Noted.\nDone.\n```json\n{\"tool\": \"x\"}\n```");
        assert_eq!(
            calls,
            [
                Ok(("remember".to_owned(), json!({"fact": "likes tea"}))),
                Ok(("list_bots".to_owned(), json!({}))),
            ]
        );
        let (_, bad) = blocks(
            "```nightherd-tool\nnonsense\n```\n```nightherd-tool\n{\"arguments\": {}}\n```\n```nightherd-tool\n{\"tool\": \"x\", \"arguments\": 3}\n```\n```nightherd-tool\n{",
        );
        assert!(bad.iter().all(Result::is_err) && bad.len() == 4, "{bad:?}");
        let many = "```nightherd-tool\n{\"tool\": \"list_bots\"}\n```\n".repeat(MAX_BLOCKS + 2);
        let (rest, calls) = blocks(&many);
        assert_eq!((rest.as_str(), calls.len()), ("", MAX_BLOCKS + 1));
        assert!(calls[MAX_BLOCKS].is_err());
        assert_eq!(
            blocks("nothing here"),
            ("nothing here".to_owned(), Vec::new())
        );
    }

    #[test]
    fn a_file_of_mcp_servers_is_written_for_the_option_that_takes_one() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("deep").join("ada.mcp.json");
        let server = McpServer {
            name: "herdr".into(),
            command: "/opt/a b/botd".into(),
            args: vec!["mcp".into(), "ada".into()],
            env: Default::default(),
        };
        let args = mcp_args("--mcp", &path, &server).unwrap();
        assert_eq!(
            args,
            ["--mcp".to_owned(), path.to_string_lossy().into_owned()]
        );
        let config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config,
            json!({"mcpServers": {"herdr": {"command": "/opt/a b/botd", "args": ["mcp", "ada"]}}})
        );
    }

    #[test]
    fn a_program_that_reports_is_stopped_by_its_stop_key() {
        let core = MemoryCore::default();
        let address = started(&core);
        core.set_status(&address, Status::Idle);
        assert_eq!(
            stop(&core, &address, &Terminal::default(), times()).unwrap(),
            Stopped::Idle
        );
        core.set_status(&address, Status::Working);
        core.state()
            .terminals
            .get_mut(&address)
            .unwrap()
            .on_interrupt = Interrupted::Stopped;
        assert_eq!(
            stop(&core, &address, &Terminal::default(), times()).unwrap(),
            Stopped::Turn
        );
        assert_eq!(core.state().terminals[&address].interrupts, 1);
        // One that does not stop is ended with its terminal.
        core.set_status(&address, Status::Working);
        core.state()
            .terminals
            .get_mut(&address)
            .unwrap()
            .on_interrupt = Interrupted::StillWorking;
        assert_eq!(
            stop(&core, &address, &Terminal::default(), times()).unwrap(),
            Stopped::Killed
        );
        assert!(core.state().terminals.is_empty());
        assert_eq!(
            stop(&core, &address, &Terminal::default(), times()).unwrap(),
            Stopped::Idle
        );
    }

    #[test]
    fn the_stop_keys_of_a_harness_are_pressed_instead() {
        let core = MemoryCore::default();
        let address = started(&core);
        core.set_status(&address, Status::Working);
        core.state().terminals.get_mut(&address).unwrap().stops_on = vec!["esc".into()];
        let known = Terminal {
            stop_keys: vec!["esc".into(), "esc".into()],
            ..Terminal::default()
        };
        assert_eq!(
            stop(&core, &address, &known, times()).unwrap(),
            Stopped::Turn
        );
        let state = core.state();
        assert_eq!(state.terminals[&address].keys, [["esc", "esc"]]);
        assert_eq!(state.terminals[&address].interrupts, 0);
    }

    #[test]
    fn a_program_that_says_nothing_has_stopped_when_its_screen_stands_still() {
        let core = MemoryCore::default();
        let address = started(&core);
        core.print(&address, "step 1\nstep 2\n^C(stopped)\n> ");
        assert_eq!(
            stop(&core, &address, &Terminal::default(), times()).unwrap(),
            Stopped::Turn
        );
        assert_eq!(core.state().terminals[&address].interrupts, 1);

        // One that keeps writing has not, and is ended.
        let core = std::sync::Arc::new(MemoryCore::default());
        let address = started(&core);
        let (writer, at) = (core.clone(), address.clone());
        let busy = thread::spawn(move || {
            while writer.state().terminals.contains_key(&at) {
                if let Some(terminal) = writer.state().terminals.get_mut(&at) {
                    terminal.screen.push('.');
                }
                thread::sleep(Duration::from_millis(3));
            }
        });
        assert_eq!(
            stop(&*core, &address, &Terminal::default(), times()).unwrap(),
            Stopped::Killed
        );
        busy.join().unwrap();
    }

    #[test]
    fn an_older_core_is_asked_with_what_it_has() {
        // No interrupt: the key is pressed by name. No keys either: the terminal is ended.
        let core = MemoryCore::default();
        let address = started(&core);
        core.set_status(&address, Status::Working);
        core.state().old = true;
        assert_eq!(
            stop(&core, &address, &Terminal::default(), times()).unwrap(),
            Stopped::Killed
        );
        assert!(core.state().terminals.is_empty());
    }
}
