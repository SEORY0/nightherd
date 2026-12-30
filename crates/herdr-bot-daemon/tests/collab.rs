//! Bots that work together (Phase 23): a whole job handed over, what a bot
//! says in a room, a question to the person from a bot that works for
//! another one, and a bot that addresses the person.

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

/// No test but a program: does something only when the daemon runs it.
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
        fakes.rig.service = None;
        let service = Service::open(&fakes.rig.home(), fakes.rig.core.clone(), fakes.options());
        fakes.rig.service = Some(Arc::new(service.unwrap()));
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
                        structured.sign_in = vec!["cached_token".into()];
                    }
                }
                Ok((harnesses, problems))
            }),
            session_env: env,
            ..self.rig.options()
        }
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

    fn working(&self, bot: &str) -> bool {
        self.ok("bot.status", json!({"id": bot}))["session"]["status"] == "working"
    }

    /// What the session of a bot passes for.
    fn session(&self, of: &str) -> String {
        let prefix = format!("session:{of}:");
        let log = || {
            let log = std::fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
            let lines = log
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap());
            let mut sessions =
                lines.filter_map(|line| line["env"]["session"].as_str().map(str::to_owned));
            sessions.rfind(|session| session.starts_with(&prefix))
        };
        self.until("the start of its program", || log().is_some());
        log().unwrap()
    }

    /// Puts a bot to work on a message that it never finishes.
    fn busy(&self, bot: &str) -> String {
        let params = json!({"bot": bot, "text": "<<slow>>", "deliver": true});
        let sent = self.ok("message.send", params);
        assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
        self.until("its turn", || self.working(bot));
        self.session(bot)
    }

    /// Lets the bot take what waits for it, until it is at work on it.
    fn takes(&self, bot: &str) {
        self.until("its turn", || {
            let _ = self.service().flush_bot(bot, true);
            self.working(bot)
        });
    }
}

fn chat(rig: &Rig, conv: &str) -> Vec<Value> {
    let listed = rig.ok("timeline.list", json!({"conv": conv, "limit": 200}));
    listed["entries"].as_array().unwrap().clone()
}

fn messages(rig: &Rig, bot: &str) -> Vec<Value> {
    let listed = rig.ok("history.list", json!({"bot": bot, "limit": 200}));
    let entries = listed["entries"].as_array().unwrap().iter();
    entries.map(|entry| entry["message"].clone()).collect()
}

fn waiting(rig: &Rig, bot: &str) -> Vec<Value> {
    let all = rig.ok("queue.list", json!({"bot": bot}));
    all["messages"].as_array().unwrap().clone()
}

fn notices(rig: &Rig) -> Vec<Value> {
    let told = rig.ok("routine.notices", json!({}));
    told["notices"].as_array().unwrap().clone()
}

/// Gives a bot in a terminal its next message, and leaves it at work on it,
/// as its harness says when a turn begins. Returns what it reads.
fn work(rig: &Rig, bot: &str, address: &str) -> String {
    rig.core.set_status(address, Status::Idle);
    let flushed = json!(rig.service().flush_bot(bot, true).unwrap());
    assert_eq!(flushed["outcome"], "delivered", "{flushed}");
    let read = common::as_read(&rig.core.received(address).pop().unwrap());
    let id = read.rsplit_once("[nightherd message ");
    let id = id.and_then(|(_, id)| id.strip_suffix(']'));
    rig.ok("bot.prompt", json!({"bot": bot, "message_id": id}));
    read
}

/// The bot's turn ends with these words, as its harness reports them.
fn ends(rig: &Rig, bot: &str, text: &str) -> Value {
    ends_with(rig, json!({"bot": bot, "text": text}))
}

/// As [`ends`], with all that the harness says of the turn; its terminal is
/// idle again.
fn ends_with(rig: &Rig, reply: Value) -> Value {
    let bot = reply["bot"].as_str().unwrap().to_owned();
    let said = rig.ok("bot.reply", reply);
    let mut state = rig.core.state();
    let mut terminals = state.terminals.values_mut();
    let of = |labels: &BTreeMap<String, String>| labels.values().any(|v| *v == bot);
    if let Some(terminal) = terminals.find(|t| of(&t.launch.labels)) {
        terminal.status = Status::Idle;
    }
    said
}

fn id(sent: &Value) -> String {
    sent["message"]["message_id"].as_str().unwrap().to_owned()
}

#[test]
fn a_whole_job_goes_to_a_bot_on_another_harness_and_its_result_shows_where_the_work_began() {
    let fakes = Fakes::new();
    // Two bots on different harnesses, both without a terminal.
    fakes.ok("bot.create", json!({"id": "ada"}));
    fakes.ok(
        "bot.create",
        json!({"id": "bob", "harness": "codex", "driver": "structured"}),
    );
    let ada = fakes.busy("ada");
    // As her tool `hand_off` asks.
    let handed = fakes.ok(
        "dm",
        json!({"from": "ada", "to": "bob", "text": "Write the summary", "hand_off": true, "caller": ada}),
    );
    let job = handed["message"].clone();
    assert_eq!(
        (&job["kind"], &job["hand_off"], &job["origin_conv"]),
        (&json!("question"), &json!(true), &json!("bot:ada")),
        "{job}"
    );
    let tree = job["work_tree"].as_str().unwrap().to_owned();
    assert!(tree.starts_with("turn:ada:"), "{job}");

    // Bob does it in his own chat, and says "Hello" at the end of his turn.
    fakes.until("the result", || {
        let _ = fakes.service().flush_bot("bob", true);
        messages(&fakes, "ada")
            .iter()
            .any(|m| m["kind"] == "answer")
    });
    let bobs = chat(&fakes, "bot:bob");
    let asked = bobs
        .iter()
        .find(|entry| entry["body"]["source"] == "question");
    let asked = asked.unwrap_or_else(|| panic!("{bobs:?}"));
    assert_eq!(
        (&asked["author"], &asked["body"]["hand_off"]),
        (&json!("bot:ada"), &json!(true)),
        "{asked}"
    );

    // The result is in the conversation the work began in, as bob's, and part of the same work.
    let result = messages(&fakes, "ada");
    let result = result.iter().rfind(|m| m["kind"] == "answer").unwrap();
    assert_eq!(
        (&result["from"], &result["hand_off"], &result["state"]),
        (&json!("bob"), &json!(true), &json!("cancelled")),
        "{result}"
    );
    assert_eq!(
        (&result["origin_conv"], &result["work_tree"]),
        (&json!("bot:ada"), &json!(tree)),
        "{result}"
    );
    let adas = chat(&fakes, "bot:ada");
    let shown = adas
        .iter()
        .find(|entry| entry["body"]["source"] == "answer");
    let shown = shown.unwrap_or_else(|| panic!("{adas:?}"));
    assert_eq!(
        (
            &shown["author"],
            &shown["body"]["text"],
            &shown["body"]["hand_off"]
        ),
        (&json!("bot:bob"), &json!("Hello"), &json!(true)),
        "{shown}"
    );
    // Ada is not given it: nothing waits for her, and she is still at her own work.
    assert_eq!(waiting(&fakes, "ada"), Vec::<Value>::new());
    assert!(fakes.working("ada"));
    // Reported once more, it is not shown once more.
    fakes.service().answers_all();
    let answers = messages(&fakes, "ada");
    let answers = answers
        .iter()
        .filter(|m| m["kind"] == "answer" && m["text"].is_string());
    assert_eq!(answers.count(), 1);
}

#[test]
fn stopping_the_bot_that_handed_a_job_over_stops_it_and_the_other_bots_own_work_goes_on() {
    let fakes = Fakes::new();
    fakes.ok("bot.create", json!({"id": "ada"}));
    fakes.ok(
        "bot.create",
        json!({"id": "bob", "harness": "codex", "driver": "structured"}),
    );
    fakes.ok("settings.update", json!({"subagents": "adapter"}));
    let ada = fakes.busy("ada");
    let handed = fakes.ok(
        "dm",
        json!({"from": "ada", "to": "bob", "text": "All of it. <<slow>>", "hand_off": true, "caller": ada}),
    );
    fakes.takes("bob");
    // Bob has work of his own beside: a subagent that the person gave him.
    let own = fakes.ok(
        "task.start",
        json!({"bot": "bob", "text": "Tidy up. <<slow>>", "harness": "claude"}),
    );
    let own = own["task"]["id"].as_str().unwrap().to_owned();
    fakes.service().tend(&own).unwrap();
    let state = |id: &str| {
        let task = fakes.ok("task.show", json!({"id": id}));
        task["task"]["state"].as_str().unwrap().to_owned()
    };
    fakes.until("bob's own at work", || state(&own) == "running");

    let stopped = fakes.ok("bot.stop", json!({"bot": "ada"}));
    assert_eq!(stopped["stopped"], true, "{stopped}");
    // Her turn, and bob's turn for her.
    assert_eq!(stopped["turns"], 2, "{stopped}");
    assert!(!fakes.working("ada") && !fakes.working("bob"));
    // What bob does for himself goes on.
    assert_eq!(state(&own), "running");
    // Nothing of the job is shown as a result: it was stopped, and stays so.
    fakes.service().answers_all();
    let adas = chat(&fakes, "bot:ada");
    let shown = adas.iter().any(|entry| {
        entry["body"]["hand_off"] == true
            && entry["body"]["source"] == "answer"
            && entry["body"]["delivery"] != "cancelled"
    });
    assert!(!shown, "{adas:?}");
    let told = messages(&fakes, "ada");
    if let Some(result) = told.iter().rfind(|m| m["kind"] == "answer") {
        assert_eq!(
            result["last_error"], "the work that handed it over was stopped",
            "{result}"
        );
    }
    assert_eq!(waiting(&fakes, "ada"), Vec::<Value>::new());
    // The job is over in bob's queue too, and is not begun again.
    let job = messages(&fakes, "bob");
    let job = job
        .iter()
        .rfind(|m| m["message_id"] == handed["message"]["message_id"])
        .unwrap();
    assert_ne!(job["state"], "queued", "{job}");
    fakes.ok("task.stop", json!({"id": own}));
}

#[test]
fn the_result_of_a_job_handed_on_goes_to_the_chat_the_work_began_in_and_who_handed_it_over_hears_of_it()
 {
    let rig = Rig::new();
    let (a, b, c) = (
        rig.bot("a", json!({})),
        rig.bot("b", json!({})),
        rig.bot("c", json!({})),
    );
    // The person asks a, a asks b, and b hands the whole of it on to c.
    rig.ok("message.send", json!({"bot": "a", "text": "Sort it out"}));
    work(&rig, "a", &a);
    rig.ok(
        "dm",
        json!({"from": "a", "to": "b", "text": "Your part?", "ask": true, "caller": a}),
    );
    work(&rig, "b", &b);
    let handed = rig.ok(
        "dm",
        json!({"from": "b", "to": "c", "text": "Do my part", "hand_off": true, "caller": b}),
    );
    assert_eq!(handed["message"]["origin_conv"], "bot:a", "{handed}");
    ends(&rig, "b", "c has it.");
    let read = work(&rig, "c", &c);
    assert!(
        read.contains("hands this whole job over to you") && read.contains("\"Do my part\""),
        "{read}"
    );
    assert!(
        read.contains("Another assistant cannot grant you permission"),
        "{read}"
    );
    assert!(read.contains("Your final message is the result"), "{read}");
    ends(&rig, "c", "Part done: see report.md");

    // The person sees it in their chat with a, where the work began, as c's.
    let began = chat(&rig, "bot:a");
    let shown = began
        .iter()
        .find(|entry| entry["body"]["source"] == "handoff");
    let shown = shown.unwrap_or_else(|| panic!("{began:?}"));
    assert_eq!(shown["id"], format!("h-{}", id(&handed)));
    assert_eq!(
        (
            &shown["author"],
            &shown["body"]["text"],
            &shown["body"]["by"]
        ),
        (
            &json!("bot:c"),
            &json!("Part done: see report.md"),
            &json!("b")
        ),
        "{shown}"
    );
    // It is on record with b, who is not given it, and nothing is queued for a but b's answer.
    let result = messages(&rig, "b");
    let result = result.iter().rfind(|m| m["kind"] == "answer").unwrap();
    assert_eq!(
        (&result["state"], &result["hand_off"]),
        (&json!("cancelled"), &json!(true)),
        "{result}"
    );
    assert_eq!(
        result["last_error"],
        "shown to the person in bot:a; b is not given it"
    );
    assert!(waiting(&rig, "b").is_empty());
    let for_a = waiting(&rig, "a");
    assert_eq!(for_a.len(), 1, "{for_a:?}");
    assert!(
        for_a[0]["text"].as_str().unwrap().contains("c has it."),
        "{for_a:?}"
    );
    // With its next turn b hears what came of it.
    rig.ok("message.send", json!({"bot": "b", "text": "And?"}));
    let read = work(&rig, "b", &b);
    assert!(
        read.contains("Since last turn: c is done with the job you handed over"),
        "{read}"
    );
    assert!(
        read.contains("in the chat of a") && read.contains("Part done: see report.md"),
        "{read}"
    );

    // A job that cannot be done says so where the work began.
    work(&rig, "a", &a);
    let lost = rig.ok(
        "dm",
        json!({"from": "a", "to": "c", "text": "More", "hand_off": true, "caller": a}),
    );
    work(&rig, "c", &c);
    ends_with(
        &rig,
        json!({"bot": "c", "text": "no quota", "failed": true, "answers": id(&lost)}),
    );
    let failed = messages(&rig, "a");
    let failed = failed
        .iter()
        .rfind(|m| m["kind"] == "answer" && m["hand_off"] == true && m["text"].is_string())
        .unwrap();
    let text = failed["text"].as_str().unwrap();
    assert!(
        text.starts_with("c could not finish what a handed over: ") && text.contains("no quota"),
        "{text}"
    );
    // Its card in the chat of a says that nothing came of it.
    let entry = format!("m-{}", failed["message_id"].as_str().unwrap());
    let shown = chat(&rig, "bot:a");
    let card = shown.iter().find(|one| one["id"] == entry.as_str());
    let card = card.unwrap_or_else(|| panic!("{shown:?}"));
    assert_eq!(
        (&card["body"]["hand_off"], &card["body"]["failed"]),
        (&json!(true), &json!(true)),
        "{card}"
    );
}

#[test]
fn a_bot_that_works_for_another_one_asks_the_person_where_the_work_began() {
    let rig = Rig::new();
    let (a, b) = (rig.bot("a", json!({})), rig.bot("b", json!({})));
    rig.ok("message.send", json!({"bot": "a", "text": "Book it"}));
    work(&rig, "a", &a);
    rig.ok(
        "dm",
        json!({"from": "a", "to": "b", "text": "Book the trip", "hand_off": true, "caller": a}),
    );
    ends(&rig, "a", "b has it.");
    work(&rig, "b", &b);
    let questions = json!([{"question": "Train or plane?", "options": ["Train", "Plane"]}]);
    let asked = rig.ok(
        "choice.ask",
        json!({"bot": "b", "questions": questions, "caller": b}),
    );
    assert_eq!(asked["shown_in"], "bot:a", "{asked}");
    let choice = asked["choices"][0].as_str().unwrap().to_owned();
    // It is b's question, and the person sees it in their chat with a too, as b's.
    let open = rig.ok("choice.list", json!({}));
    assert_eq!(
        (
            &open["choices"][0]["bot"],
            &open["choices"][0]["relayed_to"]
        ),
        (&json!("b"), &json!("bot:a")),
        "{open}"
    );
    let card = |conv: &str| {
        let entries = chat(&rig, conv);
        let card = entries
            .into_iter()
            .find(|entry| entry["id"] == format!("m-{choice}"));
        card.unwrap_or_else(|| panic!("no card in {conv}"))
    };
    let shown = card("bot:a");
    assert_eq!(
        (
            &shown["kind"],
            &shown["author"],
            &shown["body"]["state"],
            &shown["body"]["asker"]["id"]
        ),
        (
            &json!("choice"),
            &json!("bot:b"),
            &json!("open"),
            &json!("b")
        ),
        "{shown}"
    );
    assert_eq!(card("bot:b")["body"]["relayed_to"], "bot:a");
    let told = notices(&rig);
    let told = told.iter().find(|notice| notice["kind"] == "asks").unwrap();
    assert_eq!(
        (&told["bot"], &told["shown_in"]),
        (&json!("b"), &json!("bot:a")),
        "{told}"
    );

    // Another bot cannot answer it, nor the one that asks: only the person.
    for bot in [&a, &b] {
        let answer = json!({"id": choice, "picked": [0], "caller": bot});
        assert_eq!(rig.ask("choice.answer", answer), Err("not_allowed".into()));
    }
    assert_eq!(card("bot:a")["body"]["state"], "open");
    // The person answers where they saw it: the answer goes to b, and a gets nothing.
    let answered = rig.ok("choice.answer", json!({"id": choice, "picked": [0]}));
    assert_eq!(answered["message"]["bot"], "b", "{answered}");
    assert!(waiting(&rig, "a").is_empty());
    let for_b = waiting(&rig, "b");
    assert_eq!(
        (for_b.len(), &for_b[0]["kind"]),
        (1, &json!("choice")),
        "{for_b:?}"
    );
    let shown = card("bot:a");
    assert_eq!(
        (&shown["body"]["state"], &shown["body"]["answer"]),
        (&json!("answered"), &json!("Train")),
        "{shown}"
    );
    ends(&rig, "b", "Waiting for the tickets.");
    let read = work(&rig, "b", &b);
    assert!(
        read.contains("The person answered your question \"Train or plane?\": A. Train"),
        "{read}"
    );

    // One that the person closes by writing something else to b is closed in both chats.
    let questions = json!([{"question": "Window or aisle?", "options": ["Window", "Aisle"]}]);
    let asked = rig.ok(
        "choice.ask",
        json!({"bot": "b", "questions": questions, "caller": b}),
    );
    let second = asked["choices"][0].as_str().unwrap().to_owned();
    rig.ok(
        "message.send",
        json!({"bot": "b", "text": "Never mind the seat"}),
    );
    rig.advance(6_000);
    rig.service().work_tend();
    let entries = chat(&rig, "bot:a");
    let closed = entries
        .iter()
        .find(|entry| entry["id"] == format!("m-{second}"))
        .unwrap();
    assert_eq!(closed["body"]["state"], "closed", "{closed}");

    // A bot that works for the person alone asks in its own chat only.
    // (Stopped for what the person wrote, its terminal in this rig is a new one.)
    let b = rig.start("b");
    rig.ok(
        "message.send",
        json!({"bot": "b", "text": "Something else"}),
    );
    work(&rig, "b", &b);
    let questions = json!([{"question": "Tea?", "options": ["Yes", "No"]}]);
    let own = rig.ok(
        "choice.ask",
        json!({"bot": "b", "questions": questions, "caller": b}),
    );
    assert_eq!(own["shown_in"], Value::Null, "{own}");
}

fn room(rig: &Rig, settings: Value) -> (String, String) {
    let (a, b) = (rig.bot("a", json!({})), rig.bot("b", json!({})));
    let mut room = json!({"id": "r", "name": "Design", "members": ["a", "b"]});
    room.as_object_mut()
        .unwrap()
        .extend(settings.as_object().unwrap().clone());
    rig.ok("room.create", room);
    (a, b)
}

fn said(rig: &Rig) -> Vec<Value> {
    let history = rig.ok("room.history", json!({"room": "r"}));
    history["messages"].as_array().unwrap().clone()
}

#[test]
fn what_a_bot_says_last_in_a_rooms_turn_is_posted_to_the_room() {
    let rig = Rig::new();
    let (a, b) = room(&rig, json!({}));
    let asked = rig.ok("room.send", json!({"room": "r", "text": "@a what now?"}));
    let turn = asked["message"]["message_id"].clone();
    let read = work(&rig, "a", &a);
    assert!(
        read.contains("Your final message this turn is posted to the room by itself"),
        "{read}"
    );
    let reply = ends(
        &rig,
        "a",
        "Ship it. @b can you check the numbers? @user please decide by Friday.",
    );
    // It is in the room, in the turn of the person's message and one hop on, and reaches b.
    let messages = said(&rig);
    assert_eq!(messages.len(), 2, "{messages:?}");
    let posted = &messages[1];
    assert_eq!(
        (&posted["from"], &posted["hop"], &posted["turn_id"]),
        (&json!("a"), &json!(1), &turn),
        "{posted}"
    );
    assert_eq!(
        posted["text"],
        "Ship it. @b can you check the numbers? @user please decide by Friday."
    );
    assert_eq!(posted["targets"][0]["bot"], "b", "{posted}");
    assert_eq!(waiting(&rig, "b").len(), 1);
    // Not once more in a's own chat: its log has the answer, the chat no bubble of it.
    let own = chat(&rig, "bot:a");
    assert!(
        own.iter().all(|entry| entry["body"]["source"] != "reply"),
        "{own:?}"
    );
    let answer = super_last(&rig, "a");
    assert_eq!(
        (&answer["kind"], &answer["room"]),
        (&json!("reply"), &json!("r")),
        "{answer}"
    );
    // Reported once more by its harness, it is not said twice.
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "Ship it.", "message_id": reply["message_id"]}),
    );
    assert_eq!(said(&rig).len(), 2);

    // The person is told that a bot addresses them, and the room's message is marked.
    let told = notices(&rig);
    let mention = told.iter().find(|notice| notice["kind"] == "mention");
    let mention = mention.unwrap_or_else(|| panic!("{told:?}"));
    assert_eq!(
        (&mention["bot"], &mention["room"], &mention["room_name"]),
        (&json!("a"), &json!("r"), &json!("Design")),
        "{mention}"
    );
    assert!(
        notices(&rig)
            .iter()
            .all(|notice| notice["kind"] != "mention"),
        "told once"
    );
    let shown = chat(&rig, "room:r");
    let marked: Vec<_> = shown
        .iter()
        .map(|entry| entry["body"]["mentions_user"] == true)
        .collect();
    assert_eq!(marked, [false, true], "{shown:?}");

    // b has nothing to add: it says so, and what it says last is not posted.
    work(&rig, "b", &b);
    let skipped = rig.ok("room.skip", json!({"bot": "b", "caller": b}));
    assert_eq!(
        (&skipped["room"], &skipped["skipped"]),
        (&json!("r"), &json!(true)),
        "{skipped}"
    );
    ends(&rig, "b", "Nothing to add.");
    assert_eq!(said(&rig).len(), 2);
    assert!(
        chat(&rig, "bot:b")
            .iter()
            .all(|entry| entry["body"]["source"] != "reply")
    );

    // A bot that answers with the command, as before, is not posted twice.
    rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a and the date?"}),
    );
    work(&rig, "a", &a);
    rig.ok(
        "room.send",
        json!({"room": "r", "from": "a", "text": "Friday.", "caller": a}),
    );
    ends(&rig, "a", "I answered in the room.");
    let texts: Vec<_> = said(&rig).iter().map(|m| m["text"].clone()).collect();
    assert_eq!(texts.len(), 4, "{texts:?}");
    assert_eq!(texts[3], "Friday.");

    // A turn that ended in an error is the person's to see, in the bot's own chat.
    rig.ok("room.send", json!({"room": "r", "text": "@a once more"}));
    work(&rig, "a", &a);
    ends_with(
        &rig,
        json!({"bot": "a", "text": "out of credit", "failed": true}),
    );
    assert_eq!(said(&rig).len(), 5);
    assert_eq!(super_last(&rig, "a")["room"], Value::Null);

    // Outside a room's turn there is nothing to skip, and an answer stays in the chat.
    rig.ok("message.send", json!({"bot": "a", "text": "Hi"}));
    work(&rig, "a", &a);
    assert_eq!(
        rig.ask("room.skip", json!({"bot": "a", "caller": a})),
        Err("invalid".into())
    );
    ends(&rig, "a", "Hello. @user look at this when you can.");
    assert_eq!(said(&rig).len(), 5);
    let own = chat(&rig, "bot:a");
    assert!(own.iter().any(|entry| entry["body"]["source"] == "reply"
        && entry["body"]["text"] == "Hello. @user look at this when you can."));
    // Also there a bot that addresses the person is a notice.
    let told = notices(&rig);
    let mention = told
        .iter()
        .find(|notice| notice["kind"] == "mention")
        .unwrap();
    assert_eq!(
        (&mention["bot"], &mention["room"]),
        (&json!("a"), &Value::Null),
        "{mention}"
    );
}

#[test]
fn a_restart_keeps_what_was_skipped_and_who_was_addressed() {
    let mut rig = Rig::new();
    let (a, b) = room(&rig, json!({}));
    rig.ok("room.send", json!({"room": "r", "text": "@a what now?"}));
    work(&rig, "a", &a);
    ends(&rig, "a", "@user please decide by Friday.");
    assert_eq!(said(&rig).len(), 2);

    // b says it has nothing to add, and the daemon stops before its turn ends.
    rig.ok("room.send", json!({"room": "r", "text": "@b and you?"}));
    work(&rig, "b", &b);
    rig.ok("room.skip", json!({"bot": "b", "caller": b}));
    assert_eq!(said(&rig).len(), 3);
    rig.restart();

    // What it says last is still not posted, and the person is still told who addressed them.
    ends(&rig, "b", "Nothing to add.");
    assert_eq!(said(&rig).len(), 3, "{:?}", said(&rig));
    let told = notices(&rig);
    let mention = told.iter().find(|notice| notice["kind"] == "mention");
    let mention = mention.unwrap_or_else(|| panic!("{told:?}"));
    assert_eq!(
        (&mention["bot"], &mention["room"]),
        (&json!("a"), &json!("r")),
        "{mention}"
    );
    // Told once: neither again now, nor after one more restart.
    rig.restart();
    let again = notices(&rig);
    assert!(
        again.iter().all(|notice| notice["kind"] != "mention"),
        "{again:?}"
    );
    // The skip was for that one turn: the next answer of b is posted.
    rig.ok("room.send", json!({"room": "r", "text": "@b sure?"}));
    work(&rig, "b", &b);
    ends(&rig, "b", "Sure.");
    assert_eq!(said(&rig).last().unwrap()["text"], "Sure.");
}

/// The last thing on record that the bot said.
fn super_last(rig: &Rig, bot: &str) -> Value {
    let all = messages(rig, bot);
    let own = all
        .into_iter()
        .rfind(|m| m["from"] == bot && m["bot"] == "user");
    own.unwrap()
}

#[test]
fn bots_that_answer_each_other_in_a_room_end_at_its_limits() {
    let rig = Rig::new();
    let (a, b) = room(&rig, json!({"max_replies_per_turn": 100}));
    rig.ok("room.send", json!({"room": "r", "text": "@a start"}));
    // Two bots that mention each other in every answer, and never call a tool.
    let mut turns = 0;
    loop {
        let next = [("a", &a, "@b"), ("b", &b, "@a")];
        let Some((bot, address, text)) = next
            .into_iter()
            .find(|(bot, _, _)| !waiting(&rig, bot).is_empty())
        else {
            break;
        };
        turns += 1;
        assert!(turns < 20, "{:?}", said(&rig));
        work(&rig, bot, address);
        ends(&rig, bot, text);
    }
    // The hop limit of the room ends it: 3 by default.
    let messages = said(&rig);
    assert_eq!(turns, 3, "{messages:?}");
    let last = messages.last().unwrap();
    assert_eq!(
        (
            &last["hop"],
            &last["targets"][0]["state"],
            &last["targets"][0]["reason"]
        ),
        (&json!(3), &json!("blocked"), &json!("hop_limit")),
        "{last}"
    );
    // And the bot that speaks last was told so.
    let all = rig.ok("history.list", json!({"bot": "a", "limit": 200}));
    assert!(
        all.to_string().contains("The room's hop limit is reached"),
        "{all}"
    );
}

#[test]
fn every_tool_of_this_phase_is_a_request_of_the_bot_itself() {
    use herdr_bot_daemon::tools::catalog;
    let handed = catalog::request(
        "hand_off",
        &json!({"bot": "bob", "job": "All of it", "from": "eve"}),
        "ada",
    )
    .unwrap();
    assert_eq!(handed.op, "dm");
    assert_eq!(
        (
            &handed.params["from"],
            &handed.params["to"],
            &handed.params["text"],
            &handed.params["hand_off"]
        ),
        (
            &json!("ada"),
            &json!("bob"),
            &json!("All of it"),
            &json!(true)
        )
    );
    assert!(handed.params.get("ask").is_none());
    let skipped = catalog::request("skip_reply", &json!({"bot": "bob"}), "ada").unwrap();
    assert_eq!(
        (skipped.op.as_str(), &skipped.params["bot"]),
        ("room.skip", &json!("ada"))
    );
    // What the bot is told of them says what happens next.
    let told = catalog::said("hand_off", &json!({"message": {"bot": "bob"}}), "ada");
    assert!(
        told.starts_with("Handed to bob.") && told.contains("do not wait for it"),
        "{told}"
    );
    let told = catalog::said("ask_person", &json!({"shown_in": "bot:ada"}), "bob");
    assert!(told.contains("only they can answer it"), "{told}");
}

#[test]
fn a_daemon_that_starts_again_still_tells_who_handed_a_job_over_that_it_is_done() {
    let mut rig = Rig::new();
    let (a, b) = (rig.bot("a", json!({})), rig.bot("b", json!({})));
    rig.ok("message.send", json!({"bot": "a", "text": "Sort it out"}));
    work(&rig, "a", &a);
    rig.ok(
        "dm",
        json!({"from": "a", "to": "b", "text": "Do my part", "hand_off": true, "caller": a}),
    );
    ends(&rig, "a", "b has it.");
    work(&rig, "b", &b);
    ends(&rig, "b", "Part done: see report.md");
    // Written down with the skips and the mentions, until a's next turn.
    let file = rig.home().state_dir().join("collab.json");
    let kept = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
    let notes = kept()["notes"].clone();
    assert_eq!(notes.as_array().map(Vec::len), Some(1), "{notes}");
    assert_eq!(notes[0]["bot"], "a", "{notes}");

    // The daemon stops before that turn, and a hears of it all the same, once.
    rig.restart();
    rig.ok("message.send", json!({"bot": "a", "text": "And?"}));
    let read = work(&rig, "a", &a);
    assert!(
        read.contains("Since last turn: b is done with the job you handed over"),
        "{read}"
    );
    assert!(read.contains("Part done: see report.md"), "{read}");
    assert!(kept().get("notes").is_none(), "{}", kept());
    ends(&rig, "a", "Good.");
    rig.restart();
    rig.ok("message.send", json!({"bot": "a", "text": "More?"}));
    let read = work(&rig, "a", &a);
    assert!(!read.contains("the job you handed over"), "{read}");

    // A file of an earlier version, which had no such notes, is read as before.
    ends(&rig, "a", "No.");
    let old = json!({"skips": {"a": "m-1"}, "mentions": [], "next_mention": 7});
    std::fs::write(&file, old.to_string()).unwrap();
    rig.restart();
    rig.ok("message.send", json!({"bot": "a", "text": "Still there?"}));
    assert!(!work(&rig, "a", &a).contains("the job you handed over"));
}
