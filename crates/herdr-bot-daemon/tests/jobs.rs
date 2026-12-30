//! Subagents that run through the adapter of their harness (Phase 23),
//! against agents that only play their protocols: this test program once
//! more, as [`fake_agent`].

mod common;
#[path = "common/fake_agent.rs"]
mod fake_agent;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::Rig;
use herdr_bot_daemon::harness::registry;
use herdr_bot_daemon::ipc::Peer;
use herdr_bot_daemon::{Request, Response, Service, ServiceOptions};
use serde_json::{Value, json};

/// Long enough for a busy machine; nothing waits for all of it when it works.
const LONG: Duration = Duration::from_secs(20);

/// No test but a program: does something only when the daemon runs it. Which
/// protocol it plays is in its arguments, so that one daemon has agents of
/// every kind.
#[test]
fn fake_agent() {
    let Ok(role) = std::env::var("FAKE_AGENT") else {
        return;
    };
    let named = std::env::args().find_map(|arg| arg.strip_prefix("role:").map(str::to_owned));
    let role = match role.as_str() {
        "beat" => role,
        _ => named.unwrap_or(role),
    };
    fake_agent::run(&role);
    std::process::exit(0);
}

/// A rig whose harnesses are all the fake agent: it plays claude for claude,
/// codex for codex, and ACP for the rest.
struct Fakes {
    rig: Rig,
}

impl std::ops::Deref for Fakes {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl Fakes {
    fn new() -> Self {
        let mut fakes = Self { rig: Rig::new() };
        fakes.reopen();
        fakes
    }

    fn options(&self) -> ServiceOptions {
        let path = |name: &str| {
            let path = self.rig.tmp.path().join(name);
            path.to_string_lossy().into_owned()
        };
        let env = [
            ("FAKE_AGENT", "any".to_owned()),
            ("FAKE_LOG", path("log")),
            ("FAKE_BEAT", path("beat")),
            ("FAKE_ENV", "1".to_owned()),
        ];
        let env: BTreeMap<String, String> = env.map(|(k, v)| (k.to_owned(), v)).into();
        ServiceOptions {
            harnesses: Box::new(|home| {
                let (mut harnesses, problems) = registry::list(home)?;
                for harness in &mut harnesses {
                    let role = match harness.id.as_str() {
                        "claude" | "codex" => harness.id.clone(),
                        _ => "acp".to_owned(),
                    };
                    if let Some(structured) = &mut harness.structured {
                        structured.argv = fake_agent::again();
                        structured.argv.push(format!("role:{role}"));
                        // The way the fake agent signs in.
                        structured.sign_in = vec!["cached_token".into()];
                    }
                }
                Ok((harnesses, problems))
            }),
            session_env: env,
            ..self.rig.options()
        }
    }

    /// As when the daemon starts again.
    fn reopen(&mut self) {
        self.rig.service = None;
        let service = Service::open(&self.rig.home(), self.rig.core.clone(), self.options());
        self.rig.service = Some(Arc::new(service.unwrap()));
    }

    /// Takes in what the sessions say, and looks after the jobs, until
    /// something holds.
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

    /// Starts a job and gets it going, as the daemon's next look would.
    fn job(&self, params: Value) -> String {
        let started = self.ok("task.start", params);
        let id = started["task"]["id"].as_str().unwrap().to_owned();
        self.service().tend(&id).unwrap();
        id
    }

    fn task(&self, id: &str) -> Value {
        self.ok("task.show", json!({"id": id}))["task"].clone()
    }

    fn state(&self, id: &str) -> String {
        self.task(id)["state"].as_str().unwrap().to_owned()
    }

    /// Until the job is over, however it ended.
    fn over(&self, id: &str) -> Value {
        self.until("the end of the job", || {
            // The daemon's look, which notices what is over.
            let _ = self.service().tend(id);
            !["queued", "running", "blocked"].contains(&self.state(id).as_str())
        });
        self.task(id)
    }

    fn chat(&self, bot: &str) -> Vec<Value> {
        let conv = format!("bot:{bot}");
        let listed = self.ok("timeline.list", json!({"conv": conv, "limit": 200}));
        listed["entries"].as_array().unwrap().clone()
    }

    /// The card of a job in the chat of its bot.
    fn card(&self, bot: &str, id: &str) -> Value {
        let entry = format!("job-{id}");
        let found = self.chat(bot).into_iter().find(|one| one["id"] == entry);
        found.unwrap_or_else(|| panic!("no card of {id}"))
    }

    fn messages(&self, bot: &str) -> Vec<Value> {
        let listed = self.ok("history.list", json!({"bot": bot, "limit": 200}));
        let entries = listed["entries"].as_array().unwrap().iter();
        entries.map(|entry| entry["message"].clone()).collect()
    }

    /// What the agents were started with, and each line they were sent.
    fn log(&self) -> Vec<Value> {
        let log = std::fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
        let lines = log.lines();
        lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// What the session of a bot or a job passes for, and its process.
    fn session(&self, of: &str) -> (String, u32) {
        let prefix = format!("session:{of}:");
        let mut found = None;
        self.until("the start of its program", || {
            let mut lines = self.log().into_iter();
            let own = |line: &Value| {
                let session = line["env"]["session"].as_str();
                session.is_some_and(|session| session.starts_with(&prefix))
            };
            lines.rfind(own).is_some()
        });
        for line in self.log() {
            let session = line["env"]["session"].as_str().unwrap_or_default();
            if session.starts_with(&prefix) {
                let pid = u32::try_from(line["env"]["pid"].as_u64().unwrap()).unwrap();
                found = Some((session.to_owned(), pid));
            }
        }
        found.unwrap()
    }

    /// Asks as whoever the system says `line` is: a process and those it
    /// descends from.
    fn from(&self, line: &[u32], op: &str, params: Value) -> Response {
        let mut request = Request::new(op);
        request.params = params.as_object().unwrap().clone();
        let peer = Peer::Control(Some(line.to_vec()));
        self.service().handle_from(&request, &peer)
    }

    /// Lets a bot take in all that waits for it, as the daemon's looks would.
    fn settle(&self, bot: &str) {
        self.until("nothing left for it", || {
            let _ = self.service().flush_bot(bot, true);
            let waiting = self.ok("queue.list", json!({"bot": bot}));
            waiting["messages"] == json!([]) && !self.working(bot)
        });
    }

    /// Puts a bot to work on a message that it never finishes.
    fn busy(&self, bot: &str) -> String {
        self.settle(bot);
        let params = json!({"bot": bot, "text": "<<slow>>", "deliver": true});
        let sent = self.ok("message.send", params);
        assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
        self.until("its turn", || self.working(bot));
        self.session(bot).0
    }

    fn working(&self, bot: &str) -> bool {
        self.ok("bot.status", json!({"id": bot}))["session"]["status"] == "working"
    }
}

#[test]
fn a_subagent_runs_through_the_adapter_of_its_harness() {
    let fakes = Fakes::new();
    fakes.ok("bot.create", json!({"id": "a"}));
    // Claude was tried without a terminal for real: its jobs run that way by themselves.
    let id = fakes.job(json!({"bot": "a", "text": "Look it up", "title": "Look"}));
    let task = fakes.task(&id);
    assert_eq!(
        (&task["driver"], &task["harness"]),
        (&json!("structured"), &json!("claude")),
        "{task}"
    );
    assert_eq!(task.get("terminal"), None, "{task}");
    // It belongs to the conversation it began in, and is a piece of work of its own.
    let tree = format!("task:{id}");
    assert_eq!(
        (&task["origin_conv"], &task["work_tree"]),
        (&json!("bot:a"), &json!(tree)),
        "{task}"
    );

    let done = fakes.over(&id);
    assert_eq!(
        (&done["state"], &done["report"]),
        (&json!("done"), &json!("Hello")),
        "{done}"
    );
    // No terminal was opened for it.
    assert!(fakes.core.state().terminals.is_empty());
    // It had the tools of a job and no others, and the job itself as its first message.
    let starts: Vec<String> = fakes
        .log()
        .into_iter()
        .filter(|line| line.is_array())
        .map(|line| line.to_string())
        .collect();
    assert!(
        starts.iter().any(|start| start.contains("role:claude")),
        "{starts:?}"
    );
    let told = fakes
        .log()
        .into_iter()
        .find(|line| line["type"] == "user")
        .unwrap();
    let told = told["message"]["content"].to_string();
    assert!(
        told.contains("Look it up") && told.contains("Your last message is your report"),
        "{told}"
    );

    // Its card in the chat of its bot says how it ended, and with what.
    let card = fakes.card("a", &id);
    assert_eq!(
        (&card["kind"], &card["author"]),
        (&json!("system"), &json!(format!("task:{id}"))),
        "{card}"
    );
    let body = &card["body"];
    assert_eq!(
        (&body["type"], &body["state"], &body["report"]),
        (&json!("job"), &json!("done"), &json!("Hello")),
        "{body}"
    );
    assert_eq!(
        (&body["title"], &body["driver"], &body["work_tree"]),
        (&json!("Look"), &json!("structured"), &json!(tree)),
        "{body}"
    );

    // The report reaches its bot as a message that says where it belongs.
    let results: Vec<Value> = fakes
        .messages("a")
        .into_iter()
        .filter(|message| message["kind"] == "task")
        .collect();
    let result = results
        .last()
        .unwrap_or_else(|| panic!("no result in {:?}", fakes.messages("a")));
    assert_eq!(
        (&result["origin_conv"], &result["work_tree"]),
        (&json!("bot:a"), &json!(tree)),
        "{result}"
    );
    assert!(
        result["text"].as_str().unwrap().contains("Hello"),
        "{result}"
    );
}

#[test]
fn every_harness_with_an_adapter_can_do_a_job_and_the_others_keep_their_terminal() {
    let fakes = Fakes::new();
    fakes.ok("bot.create", json!({"id": "a"}));
    // Codex and the ACP agents were not tried with a real account: in a terminal, unless the person says otherwise.
    let codex = fakes.ok(
        "task.start",
        json!({"bot": "a", "text": "One", "harness": "codex"}),
    );
    assert_eq!(codex["task"]["driver"], "terminal", "{codex}");
    fakes.ok("task.stop", json!({"id": codex["task"]["id"]}));

    // For one job.
    let acp = fakes
        .job(json!({"bot": "a", "text": "Two", "harness": "opencode", "driver": "structured"}));
    assert_eq!(fakes.over(&acp)["report"], "Hello");
    // Or for all of them.
    assert_eq!(
        fakes.ok("settings.update", json!({"subagents": "adapter"}))["settings"]["subagents"],
        "adapter"
    );
    for harness in ["codex", "grok", "claude"] {
        let id = fakes.job(json!({"bot": "a", "text": "Three", "harness": harness}));
        assert_eq!(fakes.task(&id)["driver"], "structured", "{harness}");
        let done = fakes.over(&id);
        assert_eq!(
            (&done["state"], &done["report"]),
            (&json!("done"), &json!("Hello")),
            "{harness}: {done}"
        );
    }
    // Each was played in its own protocol.
    let log = fakes.log().into_iter().filter(|line| line.is_array());
    let starts: Vec<String> = log.map(|line| line.to_string()).collect();
    for role in ["role:claude", "role:codex", "role:acp"] {
        assert!(
            starts.iter().any(|start| start.contains(role)),
            "{role}: {starts:?}"
        );
    }

    // A harness without an adapter runs in a terminal, as before, and so does a job that the person wants there.
    let pi = fakes.ok(
        "task.start",
        json!({"bot": "a", "text": "Four", "harness": "pi"}),
    );
    assert_eq!(pi["task"]["driver"], "terminal", "{pi}");
    assert_eq!(
        fakes.ask(
            "task.start",
            json!({"bot": "a", "text": "Four", "harness": "pi", "driver": "structured"})
        ),
        Err("invalid".into())
    );
    let shown = fakes.ok(
        "task.start",
        json!({"bot": "a", "text": "Five", "driver": "terminal"}),
    );
    assert_eq!(shown["task"]["driver"], "terminal", "{shown}");
    // Both have a card in the chat as well.
    let id = shown["task"]["id"].as_str().unwrap();
    assert_eq!(fakes.card("a", id)["body"]["driver"], "terminal");
    assert_eq!(
        fakes.ok("settings.update", json!({"subagents": "terminal"}))["settings"]["subagents"],
        "terminal"
    );
    let again = fakes.ok("task.start", json!({"bot": "a", "text": "Six"}));
    assert_eq!(again["task"]["driver"], "terminal", "{again}");
    assert_eq!(
        fakes.ask("settings.update", json!({"subagents": "sometimes"})),
        Err("invalid".into())
    );

    // How a job runs is the person's to say, and so is the setting.
    let caller = fakes.busy("a");
    let asked = fakes.ask(
        "task.start",
        json!({"text": "Seven", "driver": "structured", "caller": caller}),
    );
    assert_eq!(asked, Err("not_allowed".into()));
    let asked = fakes.ask(
        "settings.update",
        json!({"subagents": "adapter", "caller": caller}),
    );
    assert_eq!(asked, Err("not_allowed".into()));
    // A job gets only apps that are turned on for its bot.
    let asked = fakes.ask(
        "task.start",
        json!({"bot": "a", "text": "Eight", "driver": "structured", "plugins": ["notes"]}),
    );
    assert_eq!(asked, Err("not_allowed".into()));
}

#[test]
fn what_a_subagent_asks_to_be_allowed_is_decided_in_the_chat_of_its_bot() {
    let fakes = Fakes::new();
    fakes.ok("bot.create", json!({"id": "a"}));
    let id = fakes.job(json!({"bot": "a", "text": "Build it. <<use Bash {\"command\": \"make\"}>>", "title": "Build"}));
    fakes.until("its question", || fakes.state(&id) == "blocked");

    // It waits with what waits for the person, named as this subagent's.
    let list = fakes.ok("approval.list", json!({}));
    let approvals = list["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1, "{list}");
    let approval = &approvals[0];
    assert_eq!(
        (&approval["bot"], &approval["tool"]),
        (&json!("a"), &json!("Bash")),
        "{approval}"
    );
    assert_eq!(
        (&approval["task"], &approval["subagent"]),
        (&json!(id), &json!("Build")),
        "{approval}"
    );
    assert_eq!(approval["args"]["command"], "make");
    let asked = approval["id"].as_str().unwrap().to_owned();
    // Its card is in the chat of the bot it works for, and still waits there.
    let chat = fakes.chat("a");
    let card = chat
        .iter()
        .find(|one| one["id"] == asked)
        .unwrap_or_else(|| panic!("no card in {chat:?}"));
    assert_eq!(
        (&card["kind"], &card["author"]),
        (&json!("approval"), &json!(format!("task:{id}"))),
        "{card}"
    );
    assert_eq!(card["body"]["state"], "pending", "{card}");
    assert_eq!(
        card["body"]["subagent"],
        json!({"id": id, "title": "Build"}),
        "{card}"
    );
    // And its own card says that it waits.
    assert_eq!(fakes.card("a", &id)["body"]["state"], "blocked");
    let overview = fakes.ok("overview", json!({}));
    assert!(
        overview["waiting"].to_string().contains(&asked),
        "{overview}"
    );
    // The bot itself is not what waits.
    assert_eq!(
        fakes.ok("bot.status", json!({"id": "a"}))["session"]["approvals"],
        0
    );

    // Nobody but the person decides: not the subagent, by its session or its process, and not its bot.
    let (session, pid) = fakes.session(&id);
    let decide = json!({"id": asked, "allow": true});
    let mut by_session = decide.clone();
    by_session["caller"] = json!(session);
    assert_eq!(
        fakes.ask("approval.decide", by_session),
        Err("not_allowed".into())
    );
    let by_process = fakes.from(&[pid], "approval.decide", decide.clone());
    assert_eq!(by_process.code.as_deref(), Some("not_allowed"));
    // What a subagent may ask the daemon at all is little.
    for (op, params) in [
        ("task.start", json!({"text": "More"})),
        ("bot.list", json!({})),
        ("settings.update", json!({"subagents": "adapter"})),
        ("task.stop", json!({"id": id})),
    ] {
        let refused = fakes.from(&[pid], op, params);
        assert_eq!(refused.code.as_deref(), Some("not_allowed"), "{op}");
    }
    assert_eq!(fakes.state(&id), "blocked");

    // The person's answer in that chat reaches the subagent, which goes on with it.
    assert_eq!(fakes.ok("approval.decide", decide.clone())["allowed"], true);
    let done = fakes.over(&id);
    assert_eq!(
        (&done["state"], &done["report"]),
        (&json!("done"), &json!("allowed")),
        "{done}"
    );
    assert_eq!(
        fakes.ask("approval.decide", decide),
        Err("not_found".into())
    );
    assert_eq!(fakes.ok("approval.list", json!({}))["approvals"], json!([]));
    let chat = fakes.chat("a");
    let card = chat.iter().find(|one| one["id"] == asked).unwrap();
    assert_eq!(card["body"]["state"], "allowed", "{card}");
    assert_eq!(fakes.card("a", &id)["body"]["report"], "allowed");

    // A no reaches it the same way, and what it asked is gone once it is stopped.
    let id = fakes
        .job(json!({"bot": "a", "text": "<<use Bash {\"command\": \"make\"}>>", "title": "Again"}));
    fakes.until("its question", || fakes.state(&id) == "blocked");
    let asked = fakes.ok("approval.list", json!({}))["approvals"][0]["id"].clone();
    fakes.ok("approval.decide", json!({"id": asked, "allow": false}));
    assert_eq!(fakes.over(&id)["report"], "denied");
    let id = fakes.job(
        json!({"bot": "a", "text": "<<use Bash {\"command\": \"make\"}>>", "title": "Once more"}),
    );
    fakes.until("its question", || fakes.state(&id) == "blocked");
    fakes.ok("task.stop", json!({"id": id}));
    assert_eq!(fakes.state(&id), "stopped");
    assert_eq!(fakes.ok("approval.list", json!({}))["approvals"], json!([]));
}

#[test]
fn what_a_subagent_asks_the_person_is_answered_to_it() {
    let fakes = Fakes::new();
    fakes.ok("bot.create", json!({"id": "a"}));
    let id = fakes.job(json!({"bot": "a", "text": "Pick one. <<slow>>", "title": "Pick"}));
    let (session, _) = fakes.session(&id);
    // As its tool `ask_person` asks.
    let questions = json!([{"question": "Tea?", "options": [{"label": "Yes"}, {"label": "No"}]}]);
    let asked = fakes.ok(
        "choice.ask",
        json!({"bot": id, "questions": questions, "caller": session}),
    );
    assert_eq!(
        (&asked["bot"], &asked["task"]),
        (&json!("a"), &json!(id)),
        "{asked}"
    );
    let choice = asked["choices"][0].as_str().unwrap().to_owned();
    // The person sees it in the chat of its bot, as the subagent's.
    let open = fakes.ok("choice.list", json!({"bot": "a"}));
    assert_eq!(
        open["choices"][0]["subagent"],
        json!({"id": id, "title": "Pick"}),
        "{open}"
    );
    assert_eq!(fakes.state(&id), "blocked");
    // What waits for the person says so too, for the window's first page.
    let overview = fakes.ok("overview", json!({}));
    let waits = overview["waiting"].as_array().unwrap();
    let waits = waits.iter().find(|one| one["kind"] == "choice").unwrap();
    assert_eq!(
        (&waits["id"], &waits["subagent"]),
        (&json!(choice), &json!({"id": id, "title": "Pick"})),
        "{waits}"
    );

    let before = fakes.log().len();
    fakes.ok(
        "choice.answer",
        json!({"bot": "a", "id": choice, "picked": [0]}),
    );
    // The answer is the subagent's next message, and it reports after it.
    let done = fakes.over(&id);
    assert_eq!(
        (&done["state"], &done["report"]),
        (&json!("done"), &json!("Hello")),
        "{done}"
    );
    let later = fakes.log().split_off(before);
    assert!(
        later.iter().any(|line| line.to_string().contains("Yes")),
        "{later:?}"
    );
    // Its bot is not given the answer as a message of its own.
    let answers: Vec<Value> = fakes
        .messages("a")
        .into_iter()
        .filter(|message| message["kind"] == "answer")
        .collect();
    assert!(
        answers.iter().all(|answer| answer["state"] == "cancelled"),
        "{answers:?}"
    );
}

#[test]
fn a_stop_reaches_the_work_that_was_handed_off_and_not_the_other_bots_own() {
    let fakes = Fakes::new();
    // Two bots on different harnesses, both without a terminal.
    fakes.ok("bot.create", json!({"id": "ada"}));
    fakes.ok(
        "bot.create",
        json!({"id": "bob", "harness": "codex", "driver": "structured"}),
    );
    fakes.ok("settings.update", json!({"subagents": "adapter"}));

    // Ada works for the person: she starts a subagent, and hands a part to bob.
    let ada = fakes.busy("ada");
    let adas = fakes.job(json!({"text": "Look it up. <<slow>>", "caller": ada}));
    let asked = fakes.ok("dm", json!({"from": "ada", "to": "bob", "text": "Your part? <<slow>>", "ask": true, "caller": ada}));
    let asked = asked["message"].clone();
    // The request says which conversation it began in, and which work it is part of.
    assert_eq!(asked["origin_conv"], "bot:ada", "{asked}");
    let tree = asked["work_tree"].as_str().unwrap().to_owned();
    assert!(tree.starts_with("turn:ada:"), "{asked}");
    fakes.until("bob's turn", || {
        // The daemon's look, which gives him what waits.
        let _ = fakes.service().flush_bot("bob", true);
        fakes.working("bob")
    });
    // Bob starts a subagent for her request, on another harness than his own.
    let bob = fakes.session("bob").0;
    let for_ada = fakes.job(json!({"text": "Dig. <<slow>>", "harness": "opencode", "caller": bob}));
    // And one for himself, which the person gave him.
    let bobs = fakes.job(json!({"bot": "bob", "text": "Tidy up. <<use Bash {\"command\": \"make\"}>>", "harness": "claude"}));
    fakes.until("the question of bob's own", || {
        fakes.state(&bobs) == "blocked"
    });
    fakes.until("the others at work", || {
        fakes.state(&adas) == "running" && fakes.state(&for_ada) == "running"
    });
    // All that began with ada's turn is one tree, also what another bot does for it.
    for id in [&adas, &for_ada] {
        let task = fakes.task(id);
        assert_eq!(
            (&task["origin_conv"], &task["work_tree"]),
            (&json!("bot:ada"), &json!(tree)),
            "{task}"
        );
    }
    assert_eq!(fakes.task(&bobs)["origin_conv"], "bot:bob");
    let (_, pid) = fakes.session(&for_ada);

    let stopped = fakes.ok("bot.stop", json!({"bot": "ada"}));
    // Reported only once it is so: her turn and bob's for her, her subagent and the one bob started for her.
    assert_eq!(stopped["stopped"], true, "{stopped}");
    assert_eq!(stopped["remaining"], json!([]), "{stopped}");
    assert_eq!(
        (&stopped["turns"], &stopped["tasks"]),
        (&json!(2), &json!(2)),
        "{stopped}"
    );
    assert_eq!(
        (fakes.state(&adas), fakes.state(&for_ada)),
        ("stopped".into(), "stopped".into())
    );
    assert!(!fakes.working("ada") && !fakes.working("bob"));
    // Their programs are gone: nothing is known by them any more.
    let gone = fakes.from(&[pid], "whoami", json!({}));
    assert!(!gone.body.to_string().contains(&for_ada), "{gone:?}");
    assert_eq!(fakes.card("ada", &adas)["body"]["state"], "stopped");
    assert_eq!(fakes.card("bob", &for_ada)["body"]["state"], "stopped");

    // What bob does for himself goes on: his subagent still waits for the person, and ends with their answer.
    assert_eq!(fakes.state(&bobs), "blocked");
    let waiting = fakes.ok("approval.list", json!({}));
    assert_eq!(waiting["approvals"][0]["task"], json!(bobs), "{waiting}");
    fakes.ok(
        "approval.decide",
        json!({"id": waiting["approvals"][0]["id"], "allow": true}),
    );
    let done = fakes.over(&bobs);
    assert_eq!(
        (&done["state"], &done["report"]),
        (&json!("done"), &json!("allowed")),
        "{done}"
    );
    // The next thing ada starts is work like any other, and of a tree of its own.
    let next = fakes.ok("task.start", json!({"text": "More", "caller": ada}));
    assert_ne!(next["task"]["work_tree"], json!(tree), "{next}");
}

#[test]
fn a_subagent_that_the_daemon_left_behind_is_over_and_its_bot_hears_of_it() {
    let mut fakes = Fakes::new();
    fakes.ok("bot.create", json!({"id": "a"}));
    let id = fakes.job(json!({"bot": "a", "text": "Look. <<slow>>", "title": "Look"}));
    fakes.until("its work", || fakes.state(&id) == "running");
    // One that was not begun yet is begun by the next daemon.
    let waiting = fakes.ok("task.start", json!({"bot": "a", "text": "Later"}));
    let waiting = waiting["task"]["id"].as_str().unwrap().to_owned();

    fakes.reopen();
    // Its session ended with the daemon: it is not begun again, since nobody knows how far it came.
    let task = fakes.task(&id);
    assert_eq!(task["state"], "failed", "{task}");
    assert!(
        task["error"]
            .as_str()
            .unwrap()
            .contains("the daemon stopped"),
        "{task}"
    );
    assert_eq!(fakes.card("a", &id)["body"]["state"], "failed");
    let told = fakes.messages("a");
    let told = told
        .iter()
        .find(|message| message["kind"] == "task")
        .unwrap_or_else(|| panic!("{told:?}"));
    assert_eq!(told["work_tree"], json!(format!("task:{id}")), "{told}");
    fakes.service().tend(&waiting).unwrap();
    assert_eq!(fakes.over(&waiting)["report"], "Hello");
}

// Phase 24: a routine's run in a session of its own

#[test]
fn a_routines_run_of_its_own_goes_through_the_adapter_and_is_reported() {
    let fakes = Fakes::new();
    fakes.ok("bot.create", json!({"id": "a"}));
    // Quiet and in a session of its own, as a routine is unless said otherwise.
    let made = fakes.ok("routine.create", json!({"bot": "a", "prompt": "Look at the news", "when": "every 1h", "retries": 0}));
    let routine = &made["routine"];
    assert_eq!((&routine["fresh"], &routine["quiet"]), (&json!(true), &json!(true)), "{routine}");
    let id = routine["id"].as_str().unwrap().to_owned();
    // The daemon's look, and the step of each run it began.
    let tick = || {
        for run in fakes.service().routine_tick() {
            let _ = fakes.service().step_run(&run);
        }
    };
    fakes.advance(60 * 60 * 1000);
    tick();
    let last = || fakes.ok("routine.show", json!({"id": id}))["runs"].as_array().unwrap().first().cloned().unwrap();
    let task = last()["task"].as_str().unwrap_or_else(|| panic!("no session of its own: {}", last())).to_owned();
    fakes.service().tend(&task).unwrap();
    let shown = fakes.task(&task);
    assert_eq!(shown["driver"], "structured", "{shown}");
    assert_eq!(fakes.over(&task)["report"], "Hello");
    fakes.until("the end of the run", || {
        tick();
        last()["state"] == "done"
    });
    // No terminal was opened, and the bot's own session was not asked.
    assert!(fakes.core.state().terminals.is_empty());
    let run = last();
    assert_eq!((&run["answer"], &run["delivered_to"]), (&json!("Hello"), &json!("dm")), "{run}");
    // What it was sent is the routine's brief, said to be a run.
    let sent = fakes.log().into_iter().map(|line| line.to_string()).collect::<String>();
    assert!(sent.contains("# Routine run:") && sent.contains("Look at the news"), "{sent}");
    assert!(sent.contains("no standing permission to send"), "{sent}");
    // The report is in the chat of the bot, once.
    let told: Vec<Value> = fakes.chat("a").into_iter().filter(|entry| entry.to_string().contains("Hello")).collect();
    assert_eq!(told.len(), 1, "{told:?}");
}
