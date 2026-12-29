//! The adapters against agents that only play their protocols: this test program
//! once more, as [`fake_agent`]. All three have to pass the same checks.
//!
//! `real_harness` does the same with an installed program; see there.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use herdr_bot_daemon::BotHome;
use herdr_bot_daemon::config::Autonomy;
use herdr_bot_daemon::harness::registry::{self, Protocol, Structured, Verification};
use herdr_bot_daemon::harness::*;
use serde_json::{Map, Value, json};

const PROTOCOLS: [&str; 3] = ["claude", "codex", "acp"];
/// Long enough for a busy machine; nothing waits for all of it when it works.
const LONG: Duration = Duration::from_secs(20);

// The rig

struct Rig {
    tmp: tempfile::TempDir,
    protocol: &'static str,
    env: BTreeMap<String, String>,
}

struct Open {
    session: Box<dyn Session>,
    events: Receiver<HarnessEvent>,
}

impl Rig {
    fn new(protocol: &'static str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let path = |name: &str| tmp.path().join(name).to_string_lossy().into_owned();
        let env = [
            ("FAKE_AGENT", protocol.to_owned()),
            ("FAKE_LOG", path("log")),
            ("FAKE_BEAT", path("beat")),
        ];
        let env = env.map(|(k, v)| (k.to_owned(), v)).into();
        Self { tmp, protocol, env }
    }

    fn with(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    fn spec(&self) -> SessionSpec {
        SessionSpec {
            bot: "ada".into(),
            harness: self.protocol.into(),
            argv: again(),
            args: Vec::new(),
            cwd: self.tmp.path().into(),
            model: None,
            autonomy: Autonomy::Ask,
            prompt: None,
            mcp: None,
            resume: None,
            env: self.env.clone(),
            files: self.tmp.path().join("files"),
        }
    }

    fn try_open(&self, spec: &SessionSpec) -> Result<Open, HarnessError> {
        let (sender, events) = channel();
        let session = adapter(self.protocol).open(spec, sender)?;
        Ok(Open { session, events })
    }

    fn open(&self) -> Open {
        self.try_open(&self.spec()).unwrap()
    }

    /// What the agent was started with, and then each line it was sent.
    fn log(&self) -> Vec<Value> {
        let log = fs::read_to_string(self.tmp.path().join("log")).unwrap();
        log.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn beat(&self) -> PathBuf {
        self.tmp.path().join("beat")
    }
}

/// This program as the fake agent. What an adapter adds comes after the `--`.
fn again() -> Vec<String> {
    let exe = env::current_exe().unwrap().to_string_lossy().into_owned();
    let args = ["--exact", "fake_agent", "--nocapture", "--"];
    [exe].into_iter().chain(args.map(str::to_owned)).collect()
}

fn adapter(protocol: &str) -> Box<dyn HarnessAdapter> {
    match protocol {
        "claude" => Box::new(claude::ClaudeAdapter),
        "codex" => Box::new(codex::CodexAdapter),
        _ => Box::new(acp::AcpAdapter {
            sign_in: vec!["other".into(), "cached_token".into()],
        }),
    }
}

impl Open {
    /// The events up to one that fits.
    fn until(&self, fits: impl Fn(&HarnessEvent) -> bool) -> Vec<HarnessEvent> {
        let mut seen = Vec::new();
        loop {
            match self.events.recv_timeout(LONG) {
                Ok(event) => seen.push(event),
                Err(e) => panic!("{e} after {seen:#?}"),
            }
            if fits(seen.last().unwrap()) {
                return seen;
            }
        }
    }

    fn turn(&self) -> Vec<HarnessEvent> {
        self.until(|event| matches!(event, HarnessEvent::TurnEnded { .. }))
    }

    /// Until the agent has begun to write.
    fn begun(&self) {
        self.until(|event| matches!(event, HarnessEvent::TextDelta { .. }));
    }

    fn asked(&self) -> (String, HarnessEvent) {
        let mut seen = self.until(|event| request(event).is_some());
        let event = seen.pop().unwrap();
        (request(&event).unwrap(), event)
    }
}

fn request(event: &HarnessEvent) -> Option<String> {
    match event {
        HarnessEvent::ApprovalRequested { req, .. } | HarnessEvent::QuestionAsked { req, .. } => {
            Some(req.clone())
        }
        _ => None,
    }
}

/// Events in short, without what differs between protocols.
fn short(events: &[HarnessEvent]) -> Vec<String> {
    let short = |event: &HarnessEvent| {
        Some(match event {
            HarnessEvent::Accepted { message_id } => format!("accepted {message_id}"),
            HarnessEvent::TurnStarted { turn } => format!("turn {turn}"),
            HarnessEvent::TextDelta { text, .. } => format!("+{text}"),
            HarnessEvent::TextDone { text, .. } => format!("text {text}"),
            HarnessEvent::ToolStarted { .. } => "tool".into(),
            HarnessEvent::ToolDone { ok, output, .. } => format!("done {ok} {output}"),
            HarnessEvent::ApprovalRequested { .. } => "approve?".into(),
            HarnessEvent::QuestionAsked { .. } => "question?".into(),
            HarnessEvent::TurnEnded { outcome, .. } => format!("end {outcome:?}"),
            HarnessEvent::Exited { code } => format!("exited {code:?}"),
            HarnessEvent::Status { .. } | HarnessEvent::Usage { .. } => return None,
        })
    };
    events.iter().filter_map(short).collect()
}

fn wait_for(what: &str, reached: impl Fn() -> bool) {
    let end = Instant::now() + LONG;
    while !reached() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the process that writes to `path` stopped doing so.
fn silent(path: &Path) -> bool {
    let size = || fs::metadata(path).map_or(0, |data| data.len());
    let before = size();
    thread::sleep(Duration::from_millis(300));
    before == size()
}

fn all(check: impl Fn(&'static str) + Sync) {
    thread::scope(|scope| {
        for protocol in PROTOCOLS {
            let check = &check;
            let builder = thread::Builder::new().name(protocol.into());
            builder
                .spawn_scoped(scope, move || check(protocol))
                .unwrap();
        }
    });
}

// What all have to do

#[test]
fn text_arrives_as_it_is_written() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        assert_eq!(open.session.status(), SessionStatus::Idle);
        assert_eq!(open.session.handle(), None);
        open.session.send("m1", "hello").unwrap();
        let events = open.turn();
        let expected = [
            "turn m1",
            "accepted m1",
            "+Hel",
            "+lo",
            "text Hello",
            "end Completed",
        ];
        assert_eq!(short(&events), expected);
        assert!(events.contains(&HarnessEvent::Usage {
            input: 10,
            output: 5,
            cost_usd: (protocol == "claude").then_some(0.5),
        }));
        wait_for("idle", || open.session.status() == SessionStatus::Idle);
        assert!(open.session.handle().is_some());

        // The same process takes the next one.
        open.session.send("m2", "hello").unwrap();
        assert_eq!(short(&open.turn())[..2], ["turn m2", "accepted m2"]);
        open.session.close().unwrap();
        let last = open.until(|event| matches!(event, HarnessEvent::Exited { .. }));
        assert_eq!(short(&last), ["exited Some(0)"]);
        assert!(matches!(
            open.session.send("m3", "hello"),
            Err(HarnessError::Exited)
        ));
    });
}

#[test]
fn tools_and_noise_on_stderr() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        // More than a pipe holds.
        open.session.send("m1", "noise tool").unwrap();
        let events = open.turn();
        let expected = [
            "turn m1",
            "accepted m1",
            "tool",
            "done true made",
            "+Hel",
            "+lo",
            "text Hello",
            "end Completed",
        ];
        assert_eq!(short(&events), expected);
        let args = events.iter().find_map(|event| match event {
            HarnessEvent::ToolStarted { args, .. } => Some(args),
            _ => None,
        });
        assert_eq!(args.unwrap()["command"], "make");
    });
}

#[test]
fn approvals_are_given_or_not() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        for (id, decision, answer) in [
            ("m1", Decision::Allow, "text allowed"),
            ("m2", Decision::Deny { reason: None }, "text denied"),
        ] {
            open.session.send(id, "ask").unwrap();
            let (req, event) = open.asked();
            let HarnessEvent::ApprovalRequested { args, .. } = event else {
                panic!("{event:?}")
            };
            assert_eq!(args["command"], "make");
            wait_for("waiting", || {
                open.session.status() == SessionStatus::Waiting
            });
            // It is no question, and still waits after this.
            let wrong = open.session.decide(&req, Decision::Answer(Map::new()));
            assert!(matches!(wrong, Err(HarnessError::Invalid(_))));
            assert!(matches!(
                open.session.send("m9", "hello"),
                Err(HarnessError::Busy)
            ));
            open.session.decide(&req, decision).unwrap();
            assert!(short(&open.turn()).contains(&answer.to_owned()));
            // One answer is for one request.
            let again = open.session.decide(&req, Decision::Allow);
            assert!(matches!(again, Err(HarnessError::NotWaiting(_))));
        }
    });
}

#[test]
fn an_interruption_ends_the_turn_and_not_the_session() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        assert_eq!(open.session.interrupt(LONG).unwrap(), Stopped::Idle);

        open.session.send("m1", "slow").unwrap();
        open.begun();
        assert_eq!(open.session.interrupt(LONG).unwrap(), Stopped::Turn);
        assert_eq!(open.session.status(), SessionStatus::Idle);
        // What was written so far is kept.
        assert_eq!(short(&open.turn()), ["text Hel", "end Interrupted"]);

        // Also while it waits for the person, who is then not asked any more.
        open.session.send("m2", "ask").unwrap();
        let (req, _) = open.asked();
        assert_eq!(open.session.interrupt(LONG).unwrap(), Stopped::Turn);
        let late = open.session.decide(&req, Decision::Allow);
        assert!(matches!(late, Err(HarnessError::NotWaiting(_))));
        assert_eq!(short(&open.turn()).last().unwrap(), "end Interrupted");

        open.session.send("m3", "hello").unwrap();
        assert_eq!(short(&open.turn()).last().unwrap(), "end Completed");
    });
}

#[test]
fn what_does_not_stop_is_ended_with_all_it_started() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        open.session.send("m1", "stuck").unwrap();
        open.begun();
        wait_for("its child runs", || !silent(&rig.beat()));
        let begun = Instant::now();
        let stopped = open.session.interrupt(Duration::from_millis(700)).unwrap();
        assert_eq!(stopped, Stopped::Killed);
        assert!(begun.elapsed() >= Duration::from_millis(700));
        // Nothing runs when it returns, not only soon after.
        assert!(silent(&rig.beat()));
        assert_eq!(open.session.status(), SessionStatus::Exited);
        let last = short(&open.until(|event| matches!(event, HarnessEvent::Exited { .. })));
        assert_eq!(last[..2], ["text Hel", "end Interrupted"]);
        assert!(open.session.handle().is_some());
    });
}

#[test]
fn dropping_a_session_ends_its_processes() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        open.session.send("m1", "stuck").unwrap();
        wait_for("its child runs", || !silent(&rig.beat()));
        drop(open);
        assert!(silent(&rig.beat()));
    });
}

#[test]
fn a_daemon_that_is_killed_leaves_nothing_behind() {
    let rig = Rig::new("acp");
    let argv = again();
    let mut daemon = Command::new(&argv[0])
        .args(&argv[1..])
        .envs(&rig.env)
        .env("FAKE_AGENT", "daemon")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("its child runs", || !silent(&rig.beat()));
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    wait_for("nothing runs", || silent(&rig.beat()));
}

#[test]
fn a_crash_ends_the_turn_with_its_reason() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        open.session.send("m1", "crash").unwrap();
        let events = short(&open.until(|event| matches!(event, HarnessEvent::Exited { .. })));
        assert_eq!(events.last().unwrap(), "exited Some(3)");
        let end = &events[events.len() - 2];
        assert!(
            end.starts_with("end Failed") && end.contains("it broke"),
            "{end}"
        );
        assert_eq!(open.session.interrupt(LONG).unwrap(), Stopped::Idle);
        open.session.close().unwrap();
    });
}

#[test]
fn a_message_changes_the_work_under_way() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        // With nothing under way it is a message like any other.
        open.session.steer("m1", "slow").unwrap();
        open.begun();
        open.session.steer("m2", "hello").unwrap();
        let mut events = short(&open.turn());
        match open.session.capabilities().steer {
            Steer::Native => {
                assert!(events.contains(&"accepted m2".into()), "{events:?}");
                assert_eq!(events.last().unwrap(), "end Completed");
            }
            Steer::InterruptAndRedirect => {
                assert_eq!(events.last().unwrap(), "end Interrupted");
                events = short(&open.turn());
                assert_eq!(events[..2], ["turn m2", "accepted m2"]);
                let sent = rig.log().pop().unwrap()["params"]["prompt"][0]["text"].clone();
                let sent = sent.as_str().unwrap();
                assert!(sent.starts_with("[nightherd]") && sent.ends_with("\n\nhello"));
            }
        }
    });
}

#[test]
fn a_conversation_goes_on_in_another_process() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        open.session.send("m1", "hello").unwrap();
        open.turn();
        let handle = open.session.handle().unwrap();
        drop(open);

        let mut spec = rig.spec();
        spec.resume = Some(handle.clone());
        let open = rig.try_open(&spec).unwrap();
        assert_eq!(open.session.handle(), Some(handle));
        open.session.send("m2", "hello").unwrap();
        let events = short(&open.turn());
        assert_eq!(events[..3], ["turn m2", "accepted m2", "+Hel"]);

        spec.resume = Some("gone".into());
        let gone = rig.try_open(&spec).err().unwrap();
        assert!(matches!(gone, HarnessError::CannotResume(_)), "{gone}");
    });
}

#[test]
fn requests_nobody_knows_are_refused() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let open = rig.open();
        open.session.send("m1", "odd").unwrap();
        assert!(short(&open.turn()).contains(&"text refused".into()));
    });
}

#[test]
fn a_program_that_does_not_work_says_why() {
    all(|protocol| {
        let rig = Rig::new(protocol).with("FAKE_BROKEN", "1");
        let error = rig.try_open(&rig.spec()).err().unwrap();
        assert!(matches!(error, HarnessError::Start(_)));
        assert!(error.to_string().contains("no licence"), "{error}");

        let mut spec = rig.spec();
        spec.argv = vec!["no-such-program-here".into()];
        assert!(rig.try_open(&spec).is_err());
    });
}

/// Prompt, model, autonomy and tools, in each protocol's own words.
#[test]
fn a_session_starts_as_it_was_told() {
    all(|protocol| {
        let rig = Rig::new(protocol);
        let file = rig.tmp.path().join("prompt.md");
        let mut spec = rig.spec();
        spec.model = Some("small".into());
        spec.autonomy = Autonomy::Edits;
        spec.prompt = Some(SystemPrompt {
            text: "You are Ada.".into(),
            file: file.clone(),
        });
        spec.mcp = Some(McpServer {
            name: "herdr".into(),
            command: "botd".into(),
            args: vec!["mcp".into()],
            env: [("BOT".into(), "ada".into())].into(),
        });
        let open = rig.try_open(&spec).unwrap();
        open.session.send("m1", "hello").unwrap();
        open.turn();
        open.session.send("m2", "hello").unwrap();
        open.turn();
        let log = rig.log();
        let sent = |method: &str| {
            let calls = log.iter().filter(|line| line["method"] == method);
            calls.map(|line| line["params"].clone()).collect::<Vec<_>>()
        };
        match protocol {
            "claude" => {
                let argv: Vec<_> = log[0].as_array().unwrap().iter().collect();
                let after = |option: &str| {
                    let place = argv.iter().position(|arg| **arg == option);
                    argv[place.unwrap_or_else(|| panic!("{option}")) + 1]
                        .as_str()
                        .unwrap()
                };
                assert_eq!(after("--model"), "small");
                assert_eq!(after("--permission-mode"), "acceptEdits");
                assert_eq!(after("--setting-sources"), "user");
                assert!(argv.iter().any(|arg| **arg == "--strict-mcp-config"));
                assert_eq!(after("--append-system-prompt-file"), file.to_string_lossy());
                let config = fs::read(after("--mcp-config")).unwrap();
                let config: Value = serde_json::from_slice(&config).unwrap();
                let server = &config["mcpServers"]["herdr"];
                assert_eq!(server["command"], "botd");
                assert_eq!(server["env"]["BOT"], "ada");
            }
            "codex" => {
                let thread = &sent("thread/start")[0];
                assert_eq!(thread["model"], "small");
                assert_eq!(thread["developerInstructions"], "You are Ada.");
                assert_eq!(thread["sandbox"], "workspace-write");
                assert_eq!(thread["approvalPolicy"], "on-request");
                let server = &thread["config"]["mcp_servers.herdr"];
                assert_eq!(server["command"], "botd");
            }
            _ => {
                assert_eq!(sent("authenticate")[0]["methodId"], "cached_token");
                let server = &sent("session/new")[0]["mcpServers"][0];
                assert_eq!(server["name"], "herdr");
                assert_eq!(server["env"], json!([{ "name": "BOT", "value": "ada" }]));
                assert_eq!(
                    sent("session/set_config_option")[0]["value"],
                    "vendor/small"
                );
                assert_eq!(sent("session/set_mode")[0]["modeId"], "autoEdit");
                // The first message brings the prompt, and only that one.
                let prompts = sent("session/prompt");
                assert_eq!(prompts[0]["prompt"][0]["text"], "You are Ada.");
                assert_eq!(prompts[0]["prompt"][1]["text"], "hello");
                assert_eq!(prompts[1]["prompt"][0]["text"], "hello");
            }
        }
    });
}

// What only some do

/// claude looks at a message between tools. When it only writes, that is too late.
#[test]
fn a_message_too_late_for_a_turn_begins_the_next() {
    let rig = Rig::new("claude");
    let open = rig.open();
    open.session.send("m1", "late").unwrap();
    open.begun();
    open.session.steer("m2", "hello").unwrap();
    assert_eq!(short(&open.turn()), ["text Hel", "end Completed"]);
    let between = open.session.send("m3", "hello");
    assert!(matches!(between, Err(HarnessError::Busy)));
    let next = short(&open.turn());
    assert_eq!(next[..2], ["turn m2", "accepted m2"]);
    assert_eq!(next.last().unwrap(), "end Completed");
}

#[test]
fn questions_are_answered_by_their_text() {
    for protocol in ["claude", "codex"] {
        let rig = Rig::new(protocol);
        let open = rig.open();
        open.session.send("m1", "question").unwrap();
        let (req, event) = open.asked();
        let HarnessEvent::QuestionAsked { questions, .. } = event else {
            panic!("{event:?}")
        };
        assert_eq!(questions[0]["question"], "Tea?");
        assert!(open.session.decide(&req, Decision::Allow).is_err());
        let answers = [("Tea?".to_owned(), json!("Yes"))].into_iter().collect();
        open.session
            .decide(&req, Decision::Answer(answers))
            .unwrap();
        assert!(
            short(&open.turn()).contains(&"text Yes".into()),
            "{protocol}"
        );
    }
}

#[test]
fn an_acp_agent_is_taken_for_what_it_says() {
    // One that can only load a session repeats all of it, which is not news.
    let rig = Rig::new("acp").with("FAKE_LOADS", "1");
    let mut spec = rig.spec();
    spec.resume = Some("s-1".into());
    let open = rig.try_open(&spec).unwrap();
    assert_eq!(open.session.capabilities().resume, Resume::Native);
    open.session.send("m1", "hello").unwrap();
    assert!(
        !short(&open.turn())
            .iter()
            .any(|event| event.contains("old"))
    );

    let rig = Rig::new("acp").with("FAKE_FORGETS", "1");
    let open = rig.open();
    assert_eq!(open.session.capabilities().resume, Resume::Summary);
    assert_eq!(open.session.capabilities().images, ImageInput::FilePath);
    let mut spec = rig.spec();
    spec.resume = Some("s-1".into());
    let error = rig.try_open(&spec).err().unwrap();
    assert!(matches!(error, HarnessError::CannotResume(_)));

    // Not signed in, and a model it does not have.
    let rig = Rig::new("acp").with("FAKE_LOGGED_OUT", "1");
    let error = rig.try_open(&rig.spec()).err().unwrap().to_string();
    assert!(error.contains("sign in"), "{error}");
    let rig = Rig::new("acp");
    let mut spec = rig.spec();
    spec.model = Some("huge".into());
    assert!(matches!(rig.try_open(&spec), Err(HarnessError::Invalid(_))));
}

/// Tries an installed harness. For example, in a folder of its own:
///
/// `TRY_HARNESS=claude TRY_MODEL=haiku cargo test -p herdr-bot-daemon --test harness -- --ignored --nocapture`
///
/// `TRY_PROGRAM` is the program if it is not on the `PATH`, and `TRY_ASK` a message
/// that makes the model create `made.txt` with a command it has to ask for.
#[test]
#[ignore = "needs an installed harness, and may cost something"]
fn real_harness() {
    let id = env::var("TRY_HARNESS").expect("TRY_HARNESS");
    let tmp = tempfile::tempdir().unwrap();
    let home = BotHome::at(&tmp.path().join("bots")).unwrap();
    let harness = registry::list(&home).unwrap().0;
    let harness = harness.into_iter().find(|h| h.id == id).unwrap();
    let Structured { mut argv, .. } = harness.structured.clone().unwrap();
    if let Ok(program) = env::var("TRY_PROGRAM") {
        argv[0] = program;
    }
    let ask = env::var("TRY_ASK")
        .unwrap_or_else(|_| "Run this shell command, nothing else: touch made.txt".into());
    let file = tmp.path().join("prompt.md");
    fs::write(&file, "Answer in as few words as you can.").unwrap();
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    if let Ok(config) = env::var("TRY_FILE") {
        let config = PathBuf::from(config);
        fs::copy(&config, work.join(config.file_name().unwrap())).unwrap();
    }
    let mut spec = SessionSpec {
        bot: "try".into(),
        harness: id,
        argv,
        args: Vec::new(),
        cwd: work.clone(),
        model: env::var("TRY_MODEL").ok(),
        autonomy: Autonomy::Ask,
        prompt: Some(SystemPrompt {
            text: "Answer in as few words as you can.".into(),
            file,
        }),
        mcp: None,
        resume: None,
        env: BTreeMap::new(),
        files: tmp.path().join("files"),
    };
    let open = |spec: &SessionSpec| {
        let (sender, events) = channel();
        let session = harness.adapter().unwrap().open(spec, sender).unwrap();
        Open { session, events }
    };
    let slow = "Write the numbers from 1 to 300 in words, one a line. SLOW";
    let print = |what: &str, events: &[HarnessEvent]| {
        let kinds: Vec<_> = short(events)
            .into_iter()
            .filter(|event| !event.starts_with('+'))
            .map(|event| event.chars().take(100).collect::<String>())
            .collect();
        println!("{what}: {kinds:?}");
    };

    let first = open(&spec);
    println!("{:?}", first.session.capabilities());
    first.session.send("t1", "Say hello.").unwrap();
    let events = first.turn();
    print("text", &events);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, HarnessEvent::TextDelta { .. }))
    );
    assert_eq!(short(&events).last().unwrap(), "end Completed");

    for (id, decision, made) in [
        ("t2", Decision::Deny { reason: None }, false),
        ("t3", Decision::Allow, true),
    ] {
        first.session.send(id, &ask).unwrap();
        let (req, event) = first.asked();
        println!("{event:?}");
        first.session.decide(&req, decision).unwrap();
        print("decided", &first.turn());
        assert_eq!(work.join("made.txt").exists(), made);
    }

    first.session.send("t4", slow).unwrap();
    first.begun();
    let begun = Instant::now();
    first
        .session
        .steer("t5", "Stop that. Say only: done")
        .unwrap();
    let events = first.turn();
    print("steered", &events);
    if !short(&events).contains(&"accepted t5".into()) {
        print("then", &first.turn());
    }
    println!("after {:?}", begun.elapsed());

    first.session.send("t6", slow).unwrap();
    first.begun();
    let begun = Instant::now();
    assert_eq!(first.session.interrupt(LONG).unwrap(), Stopped::Turn);
    println!("stopped after {:?}", begun.elapsed());
    print("interrupted", &first.turn());
    // A message that has it start something and not wait for it, such as `sleep 60`.
    if let Ok(background) = env::var("TRY_BACKGROUND") {
        first.session.send("b1", &background).unwrap();
        let events = first.until(|event| {
            if let Some(req) = request(event) {
                first.session.decide(&req, Decision::Allow).unwrap();
            }
            matches!(event, HarnessEvent::TurnEnded { .. })
        });
        print("background", &events);
        println!("{:?}", first.session.interrupt(LONG).unwrap());
        thread::sleep(Duration::from_secs(8));
        print("quiet?", &first.events.try_iter().collect::<Vec<_>>());
        assert_eq!(first.session.interrupt(LONG).unwrap(), Stopped::Idle);
    }
    let handle = first.session.handle();
    first.session.close().unwrap();
    drop(first);

    spec.resume = handle;
    let second = open(&spec);
    second.session.send("t7", "Say hello.").unwrap();
    let events = second.turn();
    print("resumed", &events);
    assert_eq!(short(&events).last().unwrap(), "end Completed");
    second.session.close().unwrap();
}

#[test]
fn levels_say_what_was_tried() {
    let tried: Vec<_> = registry::built_in()
        .into_iter()
        .filter(|h| h.verified != Verification::Unverified)
        .map(|h| (h.id, h.structured.unwrap().protocol, h.verified))
        .collect();
    let level = |id: &str, protocol, how| (id.to_owned(), protocol, how);
    assert_eq!(
        tried,
        [
            level("claude", Protocol::ClaudeStreamJson, Verification::Live),
            level(
                "codex",
                Protocol::CodexAppServer,
                Verification::ProtocolOnly
            ),
            level("opencode", Protocol::Acp, Verification::ProtocolOnly),
            level("grok", Protocol::Acp, Verification::Simulated),
            level("gemini", Protocol::Acp, Verification::ProtocolOnly),
        ]
    );
}

// The agent

/// No test but a program: does something only when an adapter runs it. What a
/// message says is what it does.
#[test]
fn fake_agent() {
    let Ok(role) = env::var("FAKE_AGENT") else {
        return;
    };
    match role.as_str() {
        "beat" => beat(),
        "daemon" => {
            let mut rig = Rig::new("acp");
            for name in ["FAKE_LOG", "FAKE_BEAT"] {
                rig = rig.with(name, &env::var(name).unwrap());
            }
            let open = rig.open();
            open.session.send("m1", "stuck").unwrap();
            thread::sleep(LONG * 3);
        }
        protocol => {
            let mut fake = Fake::new(protocol);
            fake.log(json!(env::args().collect::<Vec<_>>()));
            if env::var("FAKE_BROKEN").is_ok() {
                eprintln!("no licence");
                std::process::exit(1);
            }
            for line in std::io::stdin().lock().lines() {
                let line: Value = serde_json::from_str(&line.unwrap()).unwrap();
                fake.log(line.clone());
                fake.receive(&line);
            }
        }
    }
    std::process::exit(0);
}

/// Shows that it runs, for as long as it does; at most a minute.
fn beat() {
    let mut file = fs::File::create(env::var("FAKE_BEAT").unwrap()).unwrap();
    for _ in 0..3000 {
        file.write_all(b".").unwrap();
        thread::sleep(Duration::from_millis(20));
    }
}

/// Not `println!`, which the test harness may keep to itself.
fn say(message: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

struct Fake {
    protocol: String,
    turns: u32,
    /// Codex's turn, or the id of ACP's prompt.
    turn: Option<Value>,
    stuck: bool,
    /// Ends its turn before it takes in another message.
    late: bool,
    signed_in: bool,
    waits: bool,
    cost: f64,
}

impl Fake {
    fn new(protocol: &str) -> Self {
        Self {
            protocol: protocol.into(),
            turns: 0,
            turn: None,
            stuck: false,
            late: false,
            signed_in: false,
            waits: false,
            cost: 0.0,
        }
    }

    fn log(&self, line: Value) {
        let path = env::var("FAKE_LOG").unwrap();
        let mut log = fs::File::options()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(log, "{line}").unwrap();
    }

    fn receive(&mut self, line: &Value) {
        match self.protocol.as_str() {
            "claude" => self.claude(line),
            "codex" => self.codex(line),
            _ => self.acp(line),
        }
    }

    // As claude

    fn claude(&mut self, line: &Value) {
        match line["type"].as_str().unwrap() {
            "control_request" => {
                let id = &line["request_id"];
                match line["request"]["subtype"].as_str().unwrap() {
                    "initialize" if env::args().any(|arg| arg == "gone") => {
                        say(json!({
                            "type": "result", "subtype": "error_during_execution", "is_error": true,
                            "startup_failure_reason": "resume_target_not_found",
                            "errors": ["No conversation found"],
                        }));
                        std::process::exit(1);
                    }
                    "interrupt" => {
                        if self.stuck || self.turn.is_none() {
                            return;
                        }
                        if self.waits {
                            say(json!({ "type": "control_cancel_request", "request_id": "ask-1" }));
                        }
                        self.end("aborted");
                    }
                    _ => {}
                }
                let done = json!({ "subtype": "success", "request_id": id, "response": {} });
                say(json!({ "type": "control_response", "response": done }));
            }
            "control_response" => {
                let answer = &line["response"]["response"];
                let words = &answer["updatedInput"]["answers"]["Tea?"];
                self.decided(
                    line["response"]["subtype"] == "error",
                    answer["behavior"] == "allow",
                    words,
                );
            }
            "user" => {
                if std::mem::take(&mut self.late) {
                    self.end("completed");
                    thread::sleep(Duration::from_millis(500));
                }
                let mut replay = line.clone();
                replay["isReplay"] = json!(true);
                say(replay);
                self.take(json!("own"), &line["message"]["content"]);
            }
            other => panic!("{other}"),
        }
    }

    // As codex

    fn codex(&mut self, line: &Value) {
        let (id, params) = (&line["id"], &line["params"]);
        let done = |result: Value| say(json!({ "id": id, "result": result }));
        match line["method"].as_str() {
            Some("initialize") => done(json!({})),
            Some("initialized") => {}
            Some("thread/start") => done(json!({ "thread": { "id": "t-1" } })),
            Some("thread/resume") if params["threadId"] == "gone" => {
                say(json!({ "id": id, "error": { "code": -32600, "message": "no rollout found" } }))
            }
            Some("thread/resume") => {
                done(json!({ "thread": { "id": params["threadId"] } }));
            }
            Some("turn/start") => {
                self.turns += 1;
                let turn = json!(format!("turn-{}", self.turns));
                done(json!({ "turn": { "id": turn } }));
                self.tell("turn/started", json!({ "turn": { "id": turn } }));
                self.user_message(params);
                self.take(turn, &params["input"][0]["text"]);
            }
            Some("turn/steer") => {
                assert_eq!(params["expectedTurnId"], self.turn.clone().unwrap());
                done(json!({}));
                self.user_message(params);
                self.take(json!(null), &params["input"][0]["text"]);
            }
            Some("turn/interrupt") => {
                done(json!({}));
                if !self.stuck && self.turn.is_some() {
                    self.end("interrupted");
                }
            }
            Some(other) => panic!("{other}"),
            None => {
                let result = &line["result"];
                let words = &result["answers"]["q1"]["answers"][0];
                self.decided(
                    line["error"]["code"] == -32601,
                    result["decision"] == "accept",
                    words,
                );
            }
        }
    }

    fn tell(&self, method: &str, mut params: Value) {
        params["threadId"] = json!("t-1");
        say(json!({ "method": method, "params": params }));
    }

    fn user_message(&self, params: &Value) {
        let item =
            json!({ "type": "userMessage", "id": "u1", "clientId": params["clientUserMessageId"] });
        self.tell("item/completed", json!({ "item": item }));
    }

    // As an ACP agent

    fn acp(&mut self, line: &Value) {
        let (id, params) = (&line["id"], &line["params"]);
        let set = |name: &str| env::var(name).is_ok();
        let done = |result: Value| say(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        let fail = |code: i64, message: &str| {
            let error = json!({ "code": code, "message": message });
            say(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
        };
        match line["method"].as_str() {
            Some("initialize") => {
                let can = match () {
                    _ if set("FAKE_FORGETS") => json!({}),
                    _ if set("FAKE_LOADS") => json!({ "loadSession": true }),
                    _ => json!({
                        "loadSession": true, "sessionCapabilities": { "resume": {} },
                        "promptCapabilities": { "image": true },
                    }),
                };
                let methods = json!([{ "id": "browser" }, { "id": "cached_token" }]);
                done(
                    json!({ "protocolVersion": 1, "agentCapabilities": can, "authMethods": methods }),
                );
            }
            Some("authenticate") if set("FAKE_LOGGED_OUT") => fail(-32000, "no token"),
            Some("authenticate") => {
                done(json!({}));
                self.signed_in = true;
            }
            Some("session/new") if !self.signed_in => fail(-32000, "Authentication required"),
            Some("session/new") => done(json!({
                "sessionId": "s-1",
                "configOptions": [{ "id": "model", "category": "model", "type": "select", "options": [
                    { "value": "vendor/small", "name": "small" },
                ] }],
                "modes": { "currentModeId": "default", "availableModes": [{ "id": "default" }, { "id": "autoEdit" }] },
            })),
            Some("session/set_config_option" | "session/set_mode") => done(json!({})),
            Some("session/resume" | "session/load") if params["sessionId"] == "gone" => {
                fail(-32002, "no such session");
            }
            Some("session/resume") => done(json!({})),
            Some("session/load") => {
                self.update(json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "old" } }));
                done(json!({}));
            }
            Some("session/prompt") => {
                let text = params["prompt"].as_array().unwrap().last().unwrap()["text"].clone();
                self.take(id.clone(), &text);
            }
            Some("session/cancel") => {
                if !self.stuck && !self.waits && self.turn.is_some() {
                    self.end("cancelled");
                }
            }
            Some(other) => panic!("{other}"),
            None => {
                let outcome = &line["result"]["outcome"];
                if outcome["outcome"] == "cancelled" {
                    self.waits = false;
                    return self.end("cancelled");
                }
                self.decided(
                    line["error"]["code"] == -32601,
                    outcome["optionId"] == "once",
                    &Value::Null,
                );
            }
        }
    }

    fn update(&self, update: Value) {
        let params = json!({ "sessionId": "s-1", "update": update });
        say(json!({ "jsonrpc": "2.0", "method": "session/update", "params": params }));
    }

    // As any of them

    fn take(&mut self, turn: Value, text: &Value) {
        let text = text.as_str().unwrap();
        if self.turn.is_none() {
            self.turn = Some(turn);
        }
        if text.contains("noise") {
            eprintln!("{}", "noise ".repeat(100_000));
        }
        if text.contains("tool") {
            self.tool_started();
            self.tool_done(true);
        }
        match text {
            "crash" => {
                eprintln!("it broke");
                std::process::exit(3);
            }
            "stuck" => {
                self.stuck = true;
                let argv = again();
                let mut child = Command::new(&argv[0]);
                child.args(&argv[1..]).env("FAKE_AGENT", "beat");
                child.stdin(Stdio::null()).stdout(Stdio::null());
                // As claude does with its shells.
                #[cfg(unix)]
                std::os::unix::process::CommandExt::process_group(&mut child, 0);
                // Nobody waits for it: it is to be ended from outside.
                #[expect(clippy::zombie_processes)]
                child.spawn().unwrap();
                self.write(&["Hel"], false);
            }
            "slow" => self.write(&["Hel"], false),
            "late" => {
                self.late = true;
                self.write(&["Hel"], false);
            }
            "ask" => {
                self.tool_started();
                self.ask("ask");
            }
            "question" | "odd" => self.ask(text),
            _ => {
                self.write(&["Hel", "lo"], true);
                self.end("completed");
            }
        }
    }

    fn decided(&mut self, refused: bool, allowed: bool, words: &Value) {
        self.waits = false;
        let answer = match words.as_str() {
            _ if refused => "refused",
            Some(words) => words,
            None if allowed => "allowed",
            None => "denied",
        };
        if !refused && words.is_null() {
            self.tool_done(allowed);
        }
        self.write(&[answer], true);
        self.end("completed");
    }

    fn write(&self, pieces: &[&str], whole: bool) {
        let event = |event: Value| say(json!({ "type": "stream_event", "event": event }));
        if self.protocol == "claude" {
            event(json!({ "type": "message_start", "message": { "id": "msg" } }));
            event(
                json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text" } }),
            );
        }
        for text in pieces {
            match self.protocol.as_str() {
                "claude" => event(json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": { "type": "text_delta", "text": text },
                })),
                "codex" => self.tell(
                    "item/agentMessage/delta",
                    json!({ "itemId": "a1", "delta": text }),
                ),
                _ => self.update(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text },
                })),
            }
        }
        let text = pieces.concat();
        match self.protocol.as_str() {
            "claude" if whole => {
                let content = json!([{ "type": "text", "text": text }]);
                say(json!({ "type": "assistant", "message": { "id": "msg", "content": content } }));
                event(json!({ "type": "content_block_stop", "index": 0 }));
            }
            "codex" if whole => {
                let item = json!({ "type": "agentMessage", "id": "a1", "text": text });
                self.tell("item/completed", json!({ "item": item }));
            }
            _ => {}
        }
    }

    fn tool_started(&self) {
        match self.protocol.as_str() {
            "claude" => {
                let call = json!({ "type": "tool_use", "id": "c1", "name": "Bash", "input": { "command": "make" } });
                say(json!({ "type": "assistant", "message": { "id": "msg-t", "content": [call] } }));
            }
            "codex" => {
                let item = json!({ "type": "commandExecution", "id": "c1", "command": "make" });
                self.tell("item/started", json!({ "item": item }));
            }
            _ => self.update(json!({
                "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "make", "kind": "execute",
                "status": "pending",
            })),
        }
    }

    fn tool_done(&self, ok: bool) {
        match self.protocol.as_str() {
            "claude" => {
                let result = json!({ "type": "tool_result", "tool_use_id": "c1", "is_error": !ok, "content": "made" });
                say(json!({ "type": "user", "message": { "role": "user", "content": [result] } }));
            }
            "codex" => {
                let status = if ok { "completed" } else { "declined" };
                let item = json!({
                    "type": "commandExecution", "id": "c1", "command": "make",
                    "status": status, "aggregatedOutput": "made",
                });
                self.tell("item/completed", json!({ "item": item }));
            }
            _ => {
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress",
                    "rawInput": { "command": "make" },
                }));
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "c1",
                    "status": if ok { "completed" } else { "failed" },
                    "content": [{ "type": "content", "content": { "type": "text", "text": "made" } }],
                }));
            }
        }
    }

    fn ask(&mut self, what: &str) {
        self.waits = true;
        let questions =
            json!([{ "id": "q1", "question": "Tea?", "options": [{ "label": "Yes" }] }]);
        if self.protocol == "claude" {
            let request = match what {
                "ask" => {
                    json!({ "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "make" } })
                }
                "question" => {
                    json!({ "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": { "questions": questions } })
                }
                _ => json!({ "subtype": "something_new" }),
            };
            say(json!({ "type": "control_request", "request_id": "ask-1", "request": request }));
            return;
        }
        let (method, params) = match (self.protocol.as_str(), what) {
            (_, "odd") => ("something/new", json!({})),
            ("codex", "ask") => (
                "item/commandExecution/requestApproval",
                json!({ "itemId": "c1", "command": "make", "cwd": "/" }),
            ),
            ("codex", _) => (
                "item/tool/requestUserInput",
                json!({ "questions": questions }),
            ),
            _ => (
                "session/request_permission",
                json!({
                    "sessionId": "s-1",
                    "toolCall": { "toolCallId": "c1", "title": "make", "kind": "execute", "rawInput": { "command": "make" } },
                    "options": [
                        { "optionId": "always", "kind": "allow_always" },
                        { "optionId": "once", "kind": "allow_once" },
                        { "optionId": "no", "kind": "reject_once" },
                    ],
                }),
            ),
        };
        say(
            json!({ "jsonrpc": "2.0", "id": 900 + self.turns, "method": method, "params": params }),
        );
    }

    fn end(&mut self, how: &str) {
        let turn = self.turn.take().unwrap();
        self.waits = false;
        match self.protocol.as_str() {
            "claude" => {
                self.cost += 0.5;
                let aborted = how == "aborted";
                say(json!({
                    "type": "result",
                    "subtype": if aborted { "error_during_execution" } else { "success" },
                    "terminal_reason": if aborted { "aborted_tools" } else { "completed" },
                    "is_error": aborted, "result": "", "total_cost_usd": self.cost,
                    "usage": { "input_tokens": 4, "cache_read_input_tokens": 6, "output_tokens": 5 },
                }));
            }
            "codex" => {
                let last = json!({ "inputTokens": 10, "outputTokens": 5 });
                self.tell(
                    "thread/tokenUsage/updated",
                    json!({ "tokenUsage": { "last": last } }),
                );
                self.tell(
                    "turn/completed",
                    json!({ "turn": { "id": turn, "status": how } }),
                );
            }
            _ => {
                let reason = if how == "cancelled" { how } else { "end_turn" };
                let usage = json!({ "inputTokens": 10, "outputTokens": 5 });
                let result = json!({ "stopReason": reason, "usage": usage });
                say(json!({ "jsonrpc": "2.0", "id": turn, "result": result }));
            }
        }
    }
}
