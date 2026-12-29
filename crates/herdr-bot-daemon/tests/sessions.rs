//! Bots that run without a terminal, against agents that only play their
//! protocols: this test program once more, as [`fake_agent`].

mod common;
#[path = "common/fake_agent.rs"]
mod fake_agent;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::Rig;
use herdr_bot_daemon::core::Status;
use herdr_bot_daemon::harness::registry;
use herdr_bot_daemon::{Service, ServiceOptions};
use serde_json::{Value, json};

/// Long enough for a busy machine; nothing waits for all of it when it works.
const LONG: Duration = Duration::from_secs(20);
const MINUTE: u64 = 60_000;

/// No test but a program: does something only when the daemon runs it.
#[test]
fn fake_agent() {
    if let Ok(role) = std::env::var("FAKE_AGENT") {
        fake_agent::run(&role);
        std::process::exit(0);
    }
}

/// A rig whose harnesses are all the fake agent, playing one protocol:
/// `claude` for claude, `codex` for codex, `acp` for the rest.
struct Fakes {
    rig: Rig,
    env: BTreeMap<String, String>,
}

impl std::ops::Deref for Fakes {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl Fakes {
    fn new(protocol: &str) -> Self {
        Self::over(Rig::new(), protocol)
    }

    /// The same home, with the fake agents from now on.
    fn over(rig: Rig, protocol: &str) -> Self {
        let path = |name: &str| rig.tmp.path().join(name).to_string_lossy().into_owned();
        let env = [
            ("FAKE_AGENT", protocol.to_owned()),
            ("FAKE_LOG", path("log")),
            ("FAKE_BEAT", path("beat")),
            ("FAKE_ENV", "1".to_owned()),
        ];
        let mut fakes = Self {
            rig,
            env: env.map(|(k, v)| (k.to_owned(), v)).into(),
        };
        fakes.reopen();
        fakes
    }

    fn with(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.into(), value.into());
        self.reopen();
        self
    }

    fn without(mut self, name: &str) -> Self {
        self.env.remove(name);
        self.reopen();
        self
    }

    fn options(&self) -> ServiceOptions {
        ServiceOptions {
            harnesses: Box::new(|home| {
                let (mut harnesses, problems) = registry::list(home)?;
                for harness in &mut harnesses {
                    if let Some(structured) = &mut harness.structured {
                        structured.argv = fake_agent::again();
                        // The way the fake agent signs in.
                        structured.sign_in = vec!["cached_token".into()];
                    }
                }
                Ok((harnesses, problems))
            }),
            session_env: self.env.clone(),
            ..self.rig.options()
        }
    }

    /// As when the daemon starts again.
    fn reopen(&mut self) {
        self.rig.service = None;
        let service = Service::open(&self.rig.home(), self.rig.core.clone(), self.options());
        self.rig.service = Some(Arc::new(service.unwrap()));
    }

    /// Takes in what the sessions say until something holds.
    fn until(&self, what: &str, holds: impl Fn() -> bool) {
        let start = Instant::now();
        loop {
            self.service().pump();
            if holds() {
                return;
            }
            assert!(start.elapsed() < LONG, "never: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn send(&self, bot: &str, text: &str) -> Value {
        self.ok(
            "message.send",
            json!({"bot": bot, "text": text, "deliver": true}),
        )
    }

    fn session(&self, bot: &str) -> Value {
        self.ok("bot.status", json!({"id": bot}))["session"].clone()
    }

    fn status(&self, bot: &str) -> String {
        self.session(bot)["status"].as_str().unwrap().to_owned()
    }

    fn entries(&self, bot: &str) -> Vec<Value> {
        self.ok("history.list", json!({"bot": bot, "limit": 200}))["entries"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// What the bot answered, oldest first.
    fn replies(&self, bot: &str) -> Vec<Value> {
        let entries = self
            .entries(bot)
            .into_iter()
            .filter(|entry| entry["event"] == "replied" && entry["message"]["kind"] == "reply");
        entries.map(|entry| entry["message"].clone()).collect()
    }

    /// The message a reply answers, and whether more than that one went into the turn.
    fn answers(reply: &Value) -> (String, bool) {
        let key = reply["client_id"].as_str().unwrap();
        match key.strip_prefix("follows:") {
            Some(id) => (id.to_owned(), true),
            None => (key.strip_prefix("answers:").unwrap().to_owned(), false),
        }
    }

    /// Sends, and waits for the answer to it.
    fn turn(&self, bot: &str, text: &str) -> Value {
        let before = self.replies(bot).len();
        let sent = self.send(bot, text);
        assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
        self.until("an answer", || {
            self.replies(bot).len() > before && self.status(bot) != "working"
        });
        self.replies(bot).pop().unwrap()
    }

    fn state(&self, bot: &str, id: &Value) -> String {
        let all = self.ok("queue.list", json!({"bot": bot, "all": true}));
        let message = all["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["message_id"] == *id);
        message.unwrap_or_else(|| panic!("{id} of {all}"))["state"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// What the agents were started with, and each line they were sent.
    fn log(&self) -> Vec<Value> {
        let log = std::fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
        log.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The texts the agent was sent as the person's turns, as claude gets them.
    fn told(&self) -> Vec<String> {
        let lines = self.log().into_iter().filter(|line| line["type"] == "user");
        lines
            .map(|line| {
                line["message"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    /// How often the agent was started.
    fn starts(&self) -> Vec<Vec<String>> {
        let lines = self.log().into_iter().filter(|line| line.is_array());
        lines
            .map(|line| serde_json::from_value(line).unwrap())
            .collect()
    }

    /// Forgets how the bot runs, as a bot from before this build.
    fn as_from_before(&self, bot: &str) {
        let path = self.tmp.path().join(bot).join("bot.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config.as_object_mut().unwrap().remove("driver").unwrap();
        std::fs::write(path, config.to_string()).unwrap();
    }

    fn saved(&self, bot: &str) -> Value {
        serde_json::from_str(&self.read(format!(".state/sessions/{bot}.json"))).unwrap()
    }
}

#[test]
fn a_message_reaches_the_session_and_its_answer_is_recorded() {
    let fakes = Fakes::new("claude");
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path();
    let created = fakes.ok(
        "bot.create",
        json!({"id": "a", "model": "opus", "autonomy": "edits", "working_directory": cwd}),
    );
    assert_eq!(
        created["bot"]["driver"], "structured",
        "claude was tried for real"
    );
    assert_eq!(fakes.status("a"), "none");
    assert!(fakes.session("a")["capabilities"].is_object());

    let sent = fakes.send("a", "hello");
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    let id = &sent["message"]["message_id"];
    fakes.until("the answer", || !fakes.replies("a").is_empty());
    let reply = &fakes.replies("a")[0];
    assert_eq!(
        (&reply["text"], &reply["state"]),
        (&json!("Hello"), &json!("delivered")),
        "{reply}"
    );
    assert_eq!(
        Fakes::answers(reply),
        (id.as_str().unwrap().to_owned(), false),
        "{reply}"
    );
    assert_eq!(fakes.state("a", id), "delivered");
    let events: Vec<_> = fakes
        .entries("a")
        .iter()
        .map(|entry| entry["event"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(events, ["queued", "delivering", "delivered", "replied"]);

    // No terminal, and nothing typed anywhere.
    assert!(fakes.core.state().terminals.is_empty());
    let status = fakes.ok("bot.status", json!({"id": "a"}));
    assert_eq!(
        (&status["driver"], &status["terminal"]),
        (&json!("structured"), &Value::Null)
    );
    assert_eq!(status["session"]["status"], "idle");
    assert_eq!(status["session"]["harness"], "claude");
    let listed = fakes.ok("bot.list", json!({}));
    assert_eq!(listed["bots"][0]["session"]["status"], "idle");
    let overview = fakes.ok("overview", json!({})).to_string();
    assert!(overview.contains("\"session\""), "{overview}");

    // It was started with what the bot is set to, the daemon's tools, and a name of its own.
    let start = fakes.starts().pop().unwrap().join(" ");
    for part in ["--model opus", "--mcp-config", "acceptEdits"] {
        assert!(start.contains(part), "{part}: {start}");
    }
    let env = fakes
        .log()
        .into_iter()
        .find(|line| line["env"].is_object())
        .unwrap();
    assert!(
        env["env"]["session"]
            .as_str()
            .unwrap()
            .starts_with("session:a:"),
        "{env}"
    );
    assert_eq!(env["env"]["terminal"], Value::Null);
    let saved = fakes.saved("a");
    assert_eq!(saved["harness"], "claude");
    assert!(
        saved["handle"].is_string() && saved["active_turn"].is_null(),
        "{saved}"
    );
}

#[test]
fn starting_a_bot_opens_its_session() {
    let fakes = Fakes::new("codex");
    // Not tried for real: only on request.
    assert_eq!(
        fakes.ok("bot.create", json!({"id": "t", "harness": "codex"}))["bot"]["driver"],
        "terminal"
    );
    fakes.ok(
        "bot.create",
        json!({"id": "a", "harness": "codex", "driver": "structured"}),
    );
    let started = fakes.ok("bot.start", json!({"id": "a"}));
    assert_eq!(
        (&started["started"], &started["session"]["status"]),
        (&json!(true), &json!("idle")),
        "{started}"
    );
    assert_eq!(fakes.ok("bot.start", json!({"id": "a"}))["started"], false);
    assert_eq!(fakes.turn("a", "hello")["text"], "Hello");
    assert_eq!(fakes.starts().len(), 1);
    assert_eq!(
        fakes.ok("bot.start", json!({"id": "a", "restart": true}))["started"],
        true
    );
    assert_eq!(fakes.starts().len(), 2);
    // Deleted, it is gone with what was known of it.
    fakes.ok("bot.delete", json!({"id": "a"}));
    assert!(!fakes.tmp.path().join(".state/sessions/a.json").exists());
}

#[test]
fn what_the_person_writes_changes_the_work_under_way() {
    for protocol in ["claude", "acp"] {
        let fakes = Fakes::new(protocol);
        let harness = if protocol == "acp" {
            "opencode"
        } else {
            protocol
        };
        fakes.ok(
            "bot.create",
            json!({"id": "a", "harness": harness, "driver": "structured"}),
        );
        fakes.ok(
            "bot.create",
            json!({"id": "b", "harness": harness, "driver": "structured"}),
        );
        let first = fakes.send("a", "<<slow>>");
        assert_eq!(
            first["delivery"]["outcome"], "delivered",
            "{protocol}: {first}"
        );
        fakes.until("work", || fakes.status("a") == "working");

        // Another bot's message waits for the turn to end.
        let dm = fakes.ok(
            "dm",
            json!({"to": "a", "from": "b", "text": "and me", "deliver": true}),
        );
        assert_eq!(
            fakes.state("a", &dm["message"]["message_id"]),
            "queued",
            "{protocol}"
        );
        // The person's does not, also without being asked to deliver.
        let second = fakes.ok(
            "message.send",
            json!({"bot": "a", "text": "something else"}),
        );
        let id = &second["message"]["message_id"];
        fakes.until("the new instruction", || {
            fakes.state("a", id) == "delivered"
        });
        let ends = |reply: &Value| reply["text"].as_str().unwrap().ends_with("Hello");
        fakes.until("its answer", || fakes.replies("a").iter().any(ends));
        let replies = fakes.replies("a");
        let first = first["message"]["message_id"].as_str().unwrap().to_owned();
        if protocol == "acp" {
            // It cannot take one in: it was stopped, and keeps what it had said.
            assert_eq!(replies[0]["text"], "Hel\n\n[interrupted]", "{replies:?}");
            assert_eq!(Fakes::answers(&replies[0]), (first, false));
            assert_eq!(Fakes::answers(&replies[1]).0, id.as_str().unwrap());
        } else {
            // One turn that both went into.
            assert_eq!(replies.len(), 1, "{replies:?}");
            assert_eq!(Fakes::answers(&replies[0]), (first, true), "{replies:?}");
        }

        // Then the one that waited.
        fakes.until("the end of the turn", || fakes.status("a") == "idle");
        let before = fakes.replies("a").len();
        let flushed = json!(fakes.service().flush_bot("a", true).unwrap());
        assert_eq!(flushed["outcome"], "delivered", "{protocol}: {flushed}");
        fakes.until("the other answer", || fakes.replies("a").len() > before);
        assert_eq!(fakes.state("a", &dm["message"]["message_id"]), "delivered");
    }
}

#[test]
fn the_person_decides_what_a_harness_asks_about() {
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let ask = |n: usize| {
        let sent = fakes.send("a", "<<ask>>");
        assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
        fakes.until("the question", || fakes.status("a") == "blocked");
        let list = fakes.ok("approval.list", json!({}));
        let approvals = list["approvals"].as_array().unwrap();
        assert_eq!(approvals.len(), 1, "{list}");
        assert_eq!(
            (&approvals[0]["bot"], &approvals[0]["tool"]),
            (&json!("a"), &json!("Bash"))
        );
        assert_eq!(approvals[0]["args"]["command"], "make");
        assert_eq!(fakes.session("a")["approvals"], 1);
        assert_eq!(fakes.replies("a").len(), n);
        approvals[0]["id"].clone()
    };

    let id = ask(0);
    // It waits with everything else that waits for the person, and they are told once.
    let overview = fakes.ok("overview", json!({}));
    assert!(
        overview["waiting"]
            .to_string()
            .contains(id.as_str().unwrap()),
        "{overview}"
    );
    let notices = fakes.ok("routine.notices", json!({}));
    assert!(notices.to_string().contains("Bash"), "{notices}");
    // No bot decides, not the one that asks either.
    let env = fakes
        .log()
        .into_iter()
        .find(|line| line["env"].is_object())
        .unwrap();
    for caller in [env["env"]["session"].as_str().unwrap(), "session:a:k-0"] {
        let refused = fakes.ask(
            "approval.decide",
            json!({"id": id, "allow": true, "caller": caller}),
        );
        assert_eq!(refused, Err("not_allowed".into()), "{caller}");
    }
    assert_eq!(fakes.status("a"), "blocked");
    assert_eq!(
        fakes.ok("approval.decide", json!({"id": id, "allow": true}))["allowed"],
        true
    );
    fakes.until("the answer", || fakes.replies("a").len() == 1);
    assert_eq!(fakes.replies("a")[0]["text"], "allowed");
    assert_eq!(
        fakes.ask("approval.decide", json!({"id": id, "allow": true})),
        Err("not_found".into())
    );
    assert_eq!(fakes.ok("approval.list", json!({}))["approvals"], json!([]));

    fakes.until("the end of the turn", || fakes.status("a") == "idle");
    let id = ask(1);
    fakes.ok(
        "approval.decide",
        json!({"id": id, "allow": false, "reason": "not now"}),
    );
    fakes.until("the answer", || fakes.replies("a").len() == 2);
    assert_eq!(fakes.replies("a")[1]["text"], "denied");

    // The daemon's own tools that only look are not asked about, as in a terminal.
    fakes.until("the end of the turn", || fakes.status("a") == "idle");
    assert_eq!(fakes.turn("a", "<<own>>")["text"], "allowed");
    assert_eq!(fakes.ok("approval.list", json!({}))["approvals"], json!([]));
}

#[test]
fn a_question_of_the_harness_becomes_a_choice() {
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let reply = fakes.turn("a", "<<question>>");
    // The harness is told that the person sees it, and goes on.
    assert!(
        reply["text"].as_str().unwrap().contains("picks an answer"),
        "{reply}"
    );
    let choices = fakes.ok("choice.list", json!({}));
    let asked = &choices["choices"][0];
    assert_eq!(
        (&asked["bot"], &asked["question"]),
        (&json!("a"), &json!("Tea?")),
        "{choices}"
    );
    assert_eq!(asked["options"].as_array().unwrap().len(), 2);
    // What the person picks reaches the session as a message.
    let before = fakes.replies("a").len();
    fakes.ok("choice.answer", json!({"id": asked["id"], "picked": [0]}));
    let _ = fakes.service().flush_bot("a", true);
    fakes.until("the answer to the pick", || {
        fakes.replies("a").len() > before
    });
    assert!(
        fakes.told().last().unwrap().contains("Yes"),
        "{:?}",
        fakes.told()
    );
}

#[test]
fn a_conversation_goes_on_after_the_session_closed() {
    let mut fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    assert_eq!(fakes.turn("a", "the first thing")["text"], "Hello");
    let handle = fakes.saved("a")["handle"].as_str().unwrap().to_owned();
    assert!(!fakes.starts()[0].contains(&"--resume".to_owned()));

    // Unused for half an hour, it is closed; with work to do it is not.
    fakes.advance(29 * MINUTE);
    fakes.service().sessions_tend();
    assert_eq!(fakes.status("a"), "idle");
    fakes.advance(2 * MINUTE);
    fakes.service().sessions_tend();
    assert_eq!(fakes.status("a"), "none");
    assert_eq!(fakes.saved("a")["handle"], handle.as_str());

    // The next message opens it again where it was.
    assert_eq!(fakes.turn("a", "the second thing")["text"], "Hello");
    let starts = fakes.starts();
    assert_eq!(starts.len(), 2);
    let at = starts[1].iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(starts[1][at + 1], handle);
    assert!(!fakes.told().last().unwrap().contains("This session is new"));

    // The same after the daemon started again.
    fakes.reopen();
    assert_eq!(fakes.status("a"), "none");
    assert_eq!(fakes.turn("a", "the third thing")["text"], "Hello");
    assert!(fakes.starts()[2].contains(&handle));

    // A conversation the harness lost begins anew, with what was said.
    fakes.service().sessions_tend();
    fakes.ok("bot.start", json!({"id": "a", "restart": true}));
    let mut saved = fakes.saved("a");
    saved["handle"] = json!("gone");
    fakes.write(".state/sessions/a.json", &saved.to_string());
    fakes.reopen();
    assert_eq!(fakes.turn("a", "the fourth thing")["text"], "Hello");
    let told = fakes.told().pop().unwrap();
    assert!(
        told.contains("This session is new")
            && told.contains("the first thing")
            && told.contains("the fourth thing"),
        "{told}"
    );
    assert_ne!(fakes.saved("a")["handle"], "gone");
    // Told once.
    assert_eq!(fakes.turn("a", "the fifth thing")["text"], "Hello");
    assert!(!fakes.told().pop().unwrap().contains("This session is new"));
}

#[test]
fn a_bot_from_before_moves_at_its_next_start_and_is_told_so() {
    // Made in terminals: one that runs, one that does not, one with a program of
    // the person's own, and one whose harness was never tried for real.
    let rig = Rig::new();
    let running = rig.bot("run", json!({}));
    rig.ok("bot.create", json!({"id": "idle"}));
    rig.ok(
        "bot.create",
        json!({"id": "own", "harness": "mine", "command": ["my-agent"]}),
    );
    rig.ok("bot.create", json!({"id": "cdx", "harness": "codex"}));
    let fakes = Fakes::over(rig, "claude");
    for bot in ["run", "idle", "own", "cdx"] {
        fakes.as_from_before(bot);
    }
    let driver = |bot: &str| fakes.ok("bot.show", json!({"id": bot}))["bot"]["driver"].clone();

    // Nothing is decided before it starts.
    assert_eq!(driver("idle"), Value::Null);
    assert_eq!(fakes.turn("idle", "hello")["text"], "Hello");
    assert_eq!(driver("idle"), "structured");
    let notices: Vec<_> = fakes
        .entries("idle")
        .into_iter()
        .filter(|entry| entry["message"]["kind"] == "notice")
        .collect();
    assert_eq!(notices.len(), 1, "{:?}", fakes.entries("idle"));
    let notice = notices[0]["message"]["text"].as_str().unwrap();
    assert!(
        notice.contains("without a terminal")
            && notice.contains("bot update idle --driver terminal"),
        "{notice}"
    );
    // Once.
    fakes.turn("idle", "again");
    let notices = fakes
        .entries("idle")
        .into_iter()
        .filter(|entry| entry["message"]["kind"] == "notice");
    assert_eq!(notices.count(), 1);
    // And it is no message for the bot.
    assert!(
        fakes
            .told()
            .iter()
            .all(|text| !text.contains("without a terminal")),
        "{:?}",
        fakes.told()
    );

    // A terminal that runs is kept, undecided.
    fakes.ok("message.send", json!({"bot": "run", "text": "hi"}));
    fakes.core.set_status(&running, Status::Idle);
    assert_eq!(
        json!(fakes.service().flush_bot("run", true).unwrap())["outcome"],
        "delivered"
    );
    assert_eq!(fakes.core.received(&running).len(), 1);
    assert_eq!(driver("run"), Value::Null);

    // The others stay in terminals for good.
    for bot in ["own", "cdx"] {
        let started = fakes.ok("bot.start", json!({"id": bot}));
        assert!(
            started["terminal"].is_object() && started["session"].is_null(),
            "{started}"
        );
        assert_eq!(driver(bot), "terminal");
    }

    // Back to a terminal: only the person says so.
    let env = fakes
        .log()
        .into_iter()
        .find(|line| line["env"].is_object())
        .unwrap();
    let refused = fakes.ask(
        "bot.update",
        json!({"id": "idle", "driver": "terminal", "caller": env["env"]["session"]}),
    );
    assert_eq!(refused, Err("not_allowed".into()));
    assert_eq!(
        fakes.ok("bot.update", json!({"id": "idle", "driver": "terminal"}))["bot"]["driver"],
        "terminal"
    );
    let status = fakes.ok("bot.status", json!({"id": "idle"}));
    assert!(status["session"].is_null(), "{status}");
    let terminal = fakes.start("idle");
    fakes.ok("message.send", json!({"bot": "idle", "text": "typed"}));
    assert!(fakes.deliver("idle", &terminal).contains("typed"));
}

#[test]
fn a_harness_that_fails_says_so_and_nothing_else_is_tried() {
    let fakes = Fakes::new("claude").with("FAKE_BROKEN", "1");
    fakes.ok("bot.create", json!({"id": "a"}));
    let sent = fakes.send("a", "hello");
    let delivery = &sent["delivery"];
    assert_eq!(delivery["outcome"], "failed", "{sent}");
    let error = delivery["error"].as_str().unwrap();
    assert!(
        error.contains("no licence") && error.contains("bot update a --driver terminal"),
        "{error}"
    );
    // Tried again later like any failure, and then given up.
    let id = &sent["message"]["message_id"];
    assert_eq!(fakes.state("a", id), "queued");
    for _ in 0..2 {
        assert_eq!(
            json!(fakes.service().flush_bot("a", true).unwrap())["outcome"],
            "failed"
        );
    }
    assert_eq!(fakes.state("a", id), "failed");
    let session = fakes.session("a");
    assert_eq!(session["status"], "error");
    assert!(
        session["error"].as_str().unwrap().contains("no licence"),
        "{session}"
    );
    assert!(fakes.ask("bot.start", json!({"id": "a"})).is_err());
    // No terminal behind the person's back.
    assert!(fakes.core.state().terminals.is_empty());
    assert_eq!(
        fakes.ok("bot.show", json!({"id": "a"}))["bot"]["driver"],
        "structured"
    );

    // One that breaks during a turn: the turn failed, and the next one begins anew.
    let fakes = fakes.without("FAKE_BROKEN");
    let sent = fakes.send("a", "<<crash>>");
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    fakes.until("the failure", || !fakes.replies("a").is_empty());
    let reply = &fakes.replies("a")[0];
    assert_eq!(reply["state"], "failed", "{reply}");
    assert!(
        reply["text"].as_str().unwrap().contains("it broke"),
        "{reply}"
    );
    assert_eq!(
        Fakes::answers(reply).0,
        sent["message"]["message_id"].as_str().unwrap()
    );
    fakes.until("its end", || fakes.status("a") == "exited");
    assert!(
        fakes.session("a")["error"]
            .as_str()
            .unwrap()
            .contains("exit code 3")
    );
    assert_eq!(fakes.turn("a", "hello")["text"], "Hello");
}

#[test]
fn a_message_on_its_way_when_the_daemon_stopped_is_not_sent_twice() {
    let mut fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let sent = fakes.send("a", "<<slow>>");
    let id = &sent["message"]["message_id"];
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    // The daemon is gone before it hears that the harness took the message.
    fakes.rig.service = None;
    let path = fakes.tmp.path().join(".state/messages/a.jsonl");
    let log = std::fs::read_to_string(&path).unwrap();
    let (kept, last) = log.trim_end().rsplit_once('\n').unwrap();
    assert!(last.contains("\"delivered\""), "{last}");
    std::fs::write(&path, format!("{kept}\n")).unwrap();
    std::fs::remove_file(fakes.tmp.path().join(".state/sessions/a.json")).unwrap();

    fakes.reopen();
    assert_eq!(fakes.state("a", id), "failed");
    let queue = fakes.ok("queue.list", json!({"bot": "a", "all": true}));
    let error = queue["messages"][0]["last_error"].as_str().unwrap();
    assert!(
        error.contains("nobody knows whether it arrived") && error.contains("send it again"),
        "{error}"
    );
    assert_eq!(fakes.entries("a").last().unwrap()["event"], "uncertain");
    assert_eq!(
        json!(fakes.service().flush_bot("a", true).unwrap())["outcome"],
        "empty"
    );
    assert_eq!(fakes.told().len(), 1);
    // The person sends it again.
    assert_eq!(fakes.turn("a", "do it once")["text"], "Hello");
    assert_eq!(fakes.told().len(), 2);
}

#[test]
fn a_turn_under_way_when_the_daemon_stopped_has_an_end() {
    let mut fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let sent = fakes.send("a", "<<slow>>");
    fakes.until("work", || {
        fakes.saved("a")["active_turn"] == sent["message"]["message_id"]
    });
    // Killed: nothing is closed in order.
    let service = fakes.rig.service.take().unwrap();
    std::mem::forget(service.clone());
    drop(service);
    // The lock of the one that never ends is still held in this process: another home shows the same.
    let other = Fakes::new("claude");
    std::fs::create_dir_all(other.tmp.path().join(".state/sessions")).unwrap();
    for file in ["a/bot.json", ".state/sessions/a.json"] {
        let from = fakes.tmp.path().join(file);
        std::fs::create_dir_all(other.tmp.path().join(file).parent().unwrap()).unwrap();
        std::fs::copy(from, other.tmp.path().join(file)).unwrap();
    }
    let mut other = other;
    other.reopen();
    let replies = other.replies("a");
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["state"], "failed", "{replies:?}");
    assert!(
        replies[0]["text"]
            .as_str()
            .unwrap()
            .contains("the daemon stopped during this turn"),
        "{replies:?}"
    );
    assert!(other.saved("a")["active_turn"].is_null());
    // Once.
    other.reopen();
    assert_eq!(other.replies("a").len(), 1);
}

#[test]
fn long_messages_fit_a_session_and_not_a_terminal() {
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let terminal = fakes.bot("t", json!({"driver": "terminal"}));
    let long = "x".repeat(200 * 1024);
    assert_eq!(
        fakes.ask("message.send", json!({"bot": "t", "text": long})),
        Err("invalid".into())
    );
    assert_eq!(fakes.turn("a", &long)["text"], "Hello");
    assert!(fakes.told()[0].contains(&long));
    let longer = "x".repeat(256 * 1024 + 1);
    assert_eq!(
        fakes.ask("message.send", json!({"bot": "a", "text": longer})),
        Err("invalid".into())
    );
    // One that waits when its bot goes back to a terminal is not typed in: it fails with the reason.
    fakes.until("no work", || fakes.status("a") == "idle");
    fakes.advance(31 * MINUTE);
    fakes.service().sessions_tend();
    let waiting = fakes.ok("message.send", json!({"bot": "a", "text": long}));
    fakes.ok("bot.update", json!({"id": "a", "driver": "terminal"}));
    let a = fakes.start("a");
    let flushed = json!(fakes.service().flush_bot("a", true).unwrap());
    assert_eq!(flushed["outcome"], "failed", "{flushed}");
    assert_eq!(
        fakes.state("a", &waiting["message"]["message_id"]),
        "failed"
    );
    assert!(fakes.core.received(&a).is_empty() && fakes.core.received(&terminal).is_empty());
}

#[test]
fn bots_without_terminals_ask_each_other() {
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    fakes.ok("bot.create", json!({"id": "b"}));
    let asked = fakes.ok(
        "dm",
        json!({"to": "b", "from": "a", "text": "what is it?", "ask": true, "deliver": true}),
    );
    assert_eq!(asked["delivery"]["outcome"], "delivered", "{asked}");
    fakes.until("the answer of b", || !fakes.replies("b").is_empty());
    // It comes back to the one that asked, as a message of its own.
    fakes.until("the answer at a", || {
        let _ = fakes.service().flush_bot("a", true);
        fakes
            .told()
            .iter()
            .any(|text| text.contains("Hello") && text.contains("what is it?"))
    });
    fakes.until("the turn of a", || !fakes.replies("a").is_empty());
}

#[test]
fn without_a_daemon_a_session_only_waits() {
    let mut fakes = Fakes::new("claude");
    fakes.rig.service = None;
    let options = ServiceOptions {
        sessions: false,
        ..fakes.options()
    };
    fakes.rig.service = Some(Arc::new(
        Service::open(&fakes.home(), fakes.core.clone(), options).unwrap(),
    ));
    fakes.ok("bot.create", json!({"id": "a"}));
    let sent = fakes.send("a", "hello");
    assert_eq!(sent["delivery"]["outcome"], "not_ready", "{sent}");
    assert!(
        sent["delivery"]["error"]
            .as_str()
            .unwrap()
            .contains("no daemon is up"),
        "{sent}"
    );
    assert_eq!(sent["message"]["state"], "queued");
    assert!(fakes.ask("bot.start", json!({"id": "a"})).is_err());
    // The daemon delivers it.
    fakes.reopen();
    assert_eq!(
        json!(fakes.service().flush_bot("a", true).unwrap())["outcome"],
        "delivered"
    );
    fakes.until("the answer", || !fakes.replies("a").is_empty());
}
