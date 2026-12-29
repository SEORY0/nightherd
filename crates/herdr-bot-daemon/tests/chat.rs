//! What a chat is shown of a conversation: its timeline, and the events that
//! follow it while it happens.

mod common;
#[path = "common/fake_agent.rs"]
mod fake_agent;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::Rig;
use herdr_bot_daemon::core::{Report, Status};
use herdr_bot_daemon::harness::registry;
use herdr_bot_daemon::harness::terminal::StopTimes;
use herdr_bot_daemon::ipc;
use herdr_bot_daemon::service::TerminalTimes;
use herdr_bot_daemon::{Request, Service, ServiceOptions};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(20);
/// A screen has to stand still this long before a silent program gets its
/// first message, and this long before its turn is taken for over.
const SETTLE: u64 = 1_000;
const STILL: u64 = 5_000;

/// No test but a program: does something only when the daemon runs it.
#[test]
fn fake_agent() {
    if let Ok(role) = std::env::var("FAKE_AGENT") {
        fake_agent::run(&role);
        std::process::exit(0);
    }
}

/// A rig whose harnesses are all the fake agent, playing one protocol.
fn fakes(protocol: &str) -> Rig {
    let mut rig = Rig::new();
    reopen(&mut rig, protocol);
    rig
}

/// As when the daemon starts again.
fn reopen(rig: &mut Rig, protocol: &str) {
    let path = |name: &str| rig.tmp.path().join(name).to_string_lossy().into_owned();
    let env = [
        ("FAKE_AGENT", protocol.to_owned()),
        ("FAKE_LOG", path("log")),
        ("FAKE_BEAT", path("beat")),
        ("FAKE_ENV", "1".to_owned()),
    ];
    let env: BTreeMap<String, String> = env.map(|(k, v)| (k.to_owned(), v)).into();
    let options = ServiceOptions {
        harnesses: Box::new(|home| {
            let (mut harnesses, problems) = registry::list(home)?;
            for harness in &mut harnesses {
                if let Some(structured) = &mut harness.structured {
                    structured.argv = fake_agent::again();
                    structured.sign_in = vec!["cached_token".into()];
                }
            }
            Ok((harnesses, problems))
        }),
        session_env: env,
        // Looks at terminals are short, on the tests' clock.
        terminal: TerminalTimes {
            settle: Duration::from_millis(SETTLE),
            turn_still: Duration::from_millis(STILL),
            reply_grace: Duration::from_millis(500),
            start_grace: Duration::from_millis(1_000),
            stop: StopTimes {
                deadline: Duration::from_secs(2),
                still: Duration::from_millis(20),
                poll: Duration::from_millis(5),
            },
        },
        ..rig.options()
    };
    rig.service = None;
    let service = Service::open(&rig.home(), rig.core.clone(), options);
    rig.service = Some(Arc::new(service.unwrap()));
}

/// Takes in what the sessions say until something holds.
fn until(rig: &Rig, what: &str, holds: impl Fn() -> bool) {
    let start = Instant::now();
    loop {
        rig.service().pump();
        if holds() {
            return;
        }
        assert!(start.elapsed() < LONG, "never: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn session(rig: &Rig, id: &str, harness: &str) {
    rig.ok(
        "bot.create",
        json!({"id": id, "harness": harness, "driver": "structured"}),
    );
}

fn send(rig: &Rig, bot: &str, text: &str) -> String {
    let sent = rig.ok(
        "message.send",
        json!({"bot": bot, "text": text, "deliver": true}),
    );
    sent["message"]["message_id"].as_str().unwrap().to_owned()
}

fn timeline(rig: &Rig, conv: &str) -> Value {
    rig.ok("timeline.list", json!({"conv": conv}))
}

fn entries(rig: &Rig, conv: &str) -> Vec<Value> {
    timeline(rig, conv)["entries"].as_array().unwrap().clone()
}

/// The cursor to follow everything from.
fn cursor(rig: &Rig) -> String {
    rig.ok("events.since", json!({}))["cursor"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// What happened since `cursor`, which moves on.
fn events(rig: &Rig, cursor: &mut String) -> Vec<Value> {
    let mut all = Vec::new();
    loop {
        let batch = rig.ok(
            "events.since",
            json!({"cursor": cursor.as_str(), "wait_ms": 0}),
        );
        assert_eq!(batch["reset"], false, "{batch}");
        *cursor = batch["cursor"].as_str().unwrap().to_owned();
        let events = batch["events"].as_array().unwrap();
        if events.is_empty() {
            return all;
        }
        all.extend(events.iter().cloned());
    }
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

/// The turns that ended, as the timeline says.
fn turns(rig: &Rig, bot: &str) -> Vec<Value> {
    let all = entries(rig, &format!("bot:{bot}")).into_iter();
    all.filter(|entry| entry["body"]["type"] == "turn")
        .collect()
}

/// The harness whose adapter speaks `protocol`.
fn harness(protocol: &str) -> &str {
    if protocol == "acp" {
        "opencode"
    } else {
        protocol
    }
}

fn status(rig: &Rig, bot: &str) -> String {
    let status = rig.ok("bot.status", json!({"id": bot}));
    status["session"]["status"].as_str().unwrap().to_owned()
}

/// The entries of the bot's conversation that hold for `is`.
fn where_(rig: &Rig, bot: &str, is: impl Fn(&Value) -> bool) -> Vec<Value> {
    let all = entries(rig, &format!("bot:{bot}")).into_iter();
    all.filter(|entry| is(entry)).collect()
}

/// What the bot wrote, one text for each bubble.
fn texts(rig: &Rig, bot: &str) -> Vec<String> {
    let author = format!("bot:{bot}");
    let said = where_(rig, bot, |entry| {
        entry["author"] == author.as_str() && entry["kind"] == "text"
    });
    said.iter()
        .map(|entry| entry["body"]["text"].as_str().unwrap().to_owned())
        .collect()
}

/// The entry of a message.
fn message(rig: &Rig, bot: &str, id: &str) -> Value {
    let id = format!("m-{id}");
    where_(rig, bot, |entry| entry["id"] == id.as_str())
        .pop()
        .unwrap()
}

fn outcomes(rig: &Rig, bot: &str) -> Vec<String> {
    let turns = turns(rig, bot);
    turns
        .iter()
        .map(|turn| turn["body"]["outcome"].as_str().unwrap().to_owned())
        .collect()
}

/// The replies that routines, channels and other bots read.
fn replies(rig: &Rig, bot: &str) -> Vec<Value> {
    let history = rig.ok("history.list", json!({"bot": bot, "limit": 200}));
    let entries = history["entries"].as_array().unwrap().iter();
    let replies =
        entries.filter(|entry| entry["event"] == "replied" && entry["message"]["kind"] == "reply");
    replies.map(|entry| entry["message"].clone()).collect()
}

/// Whether `wanted` stand in `all` in this order, with whatever between them.
fn in_order(all: &[&str], wanted: &[&str]) -> bool {
    let mut all = all.iter();
    wanted.iter().all(|wanted| all.any(|kind| kind == wanted))
}

#[test]
fn a_turn_is_shown_as_texts_and_tools_while_it_happens() {
    for protocol in ["claude", "codex", "acp"] {
        let rig = fakes(protocol);
        session(&rig, "a", harness(protocol));
        let mut at = cursor(&rig);
        let sent = send(&rig, "a", "<<steps>>");
        until(&rig, "the end of the turn", || !turns(&rig, "a").is_empty());

        // Each text is a bubble of its own, with the tool between them.
        let shown = entries(&rig, "bot:a");
        let of: Vec<_> = shown
            .iter()
            .map(|entry| entry["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            of,
            ["text", "text", "tool", "text", "system"],
            "{protocol}: {shown:?}"
        );
        assert_eq!(texts(&rig, "a"), ["Look", "Done"], "{protocol}");
        let (asked, tool, turn) = (&shown[0], &shown[2], &shown[4]);
        assert_eq!(
            (
                &asked["author"],
                &asked["body"]["text"],
                &asked["body"]["delivery"]
            ),
            (&json!("user"), &json!("<<steps>>"), &json!("delivered")),
            "{protocol}"
        );
        assert_eq!(
            (
                &tool["body"]["status"],
                &tool["body"]["output"],
                &tool["body"]["input"]["command"]
            ),
            (&json!("done"), &json!("made"), &json!("make")),
            "{protocol}: {tool}"
        );
        assert!(tool["body"]["duration_ms"].is_u64(), "{protocol}: {tool}");
        assert_eq!(
            turn["body"],
            json!({"type": "turn", "outcome": "completed"}),
            "{protocol}"
        );
        // All of one turn: the one that the message began.
        assert!(
            shown.iter().all(|entry| entry["turn"] == sent.as_str()),
            "{protocol}: {shown:?}"
        );

        // What others read of it is still one answer, which is the last bubble.
        let said = replies(&rig, "a");
        assert_eq!(said.len(), 1, "{protocol}: {said:?}");
        assert!(
            said[0]["text"].as_str().unwrap().ends_with("Done"),
            "{protocol}: {said:?}"
        );
        assert_eq!(
            shown[3]["body"]["reply"], said[0]["message_id"],
            "{protocol}"
        );

        // And who followed it saw each of them when it happened.
        let events = events(&rig, &mut at);
        let wanted = [
            "entry",
            "turn_started",
            "delta",
            "entry",
            "entry",
            "update",
            "delta",
            "entry",
            "turn_ended",
        ];
        assert!(in_order(&kinds(&events), &wanted), "{protocol}: {events:?}");
        let first = events
            .iter()
            .find(|event| event["type"] == "delta")
            .unwrap();
        assert_eq!(
            (&first["text"], &first["turn"]),
            (&json!("Look"), &json!(sent)),
            "{protocol}"
        );
        let ended = events
            .iter()
            .find(|event| event["type"] == "turn_ended")
            .unwrap();
        assert_eq!(
            (&ended["outcome"], &ended["entry"]),
            (&json!("completed"), &turn["id"]),
            "{protocol}"
        );
        assert!(
            events.iter().all(|event| event["conv"] == "bot:a"),
            "{protocol}"
        );
        let live = &timeline(&rig, "bot:a")["live"];
        assert_eq!(
            (&live["turn"], &live["parts"]),
            (&Value::Null, &json!([])),
            "{protocol}"
        );
    }
}

#[test]
fn what_a_session_writes_first_is_there_within_a_second() {
    for protocol in ["claude", "codex", "acp"] {
        let rig = fakes(protocol);
        session(&rig, "a", harness(protocol));
        // Its program runs by now.
        send(&rig, "a", "hello");
        until(&rig, "the first answer", || outcomes(&rig, "a").len() == 1);

        let mut at = cursor(&rig);
        let start = Instant::now();
        send(&rig, "a", "<<slow>>");
        // Nobody else takes in what the session says: who waits does.
        let written = loop {
            let batch = rig.ok(
                "events.since",
                json!({"cursor": at, "conv": "bot:a", "wait_ms": 5_000}),
            );
            at = batch["cursor"].as_str().unwrap().to_owned();
            let events = batch["events"].as_array().unwrap();
            if let Some(delta) = events.iter().find(|event| event["type"] == "delta") {
                break delta.clone();
            }
            assert!(start.elapsed() < LONG, "{protocol}: nothing was written");
        };
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{protocol}: {:?}",
            start.elapsed()
        );
        assert_eq!(written["text"], "Hel", "{protocol}");

        // A chat that is opened now shows the turn where it is.
        let now = timeline(&rig, "bot:a");
        let live = &now["live"];
        assert_eq!(live["status"]["status"], "working", "{protocol}: {now}");
        assert_eq!(
            live["parts"],
            json!([{"part": written["part"], "text": "Hel"}]),
            "{protocol}"
        );
        assert_eq!(live["turn"], written["turn"], "{protocol}");
        assert_eq!(now["cursor"], json!(at), "{protocol}");
        assert_eq!(
            texts(&rig, "a"),
            ["Hello"],
            "{protocol}: it is not said yet"
        );

        // Stopped by the person, it keeps what it had written, and is not gone on with.
        rig.ok("bot.interrupt", json!({"bot": "a"}));
        until(&rig, "the end of the turn", || {
            outcomes(&rig, "a").len() == 2
        });
        assert_eq!(outcomes(&rig, "a")[1], "interrupted_by_user", "{protocol}");
        let partial = where_(&rig, "a", |entry| entry["body"]["partial"] == true);
        assert_eq!(
            partial.len(),
            1,
            "{protocol}: {:#?}",
            entries(&rig, "bot:a")
        );
        assert_eq!(partial[0]["body"]["text"], "Hel", "{protocol}");
        let now = timeline(&rig, "bot:a");
        assert_eq!(
            (&now["continue"], &now["live"]["parts"]),
            (&Value::Null, &json!([])),
            "{protocol}"
        );
        assert_eq!(
            rig.ask("turn.continue", json!({"bot": "a"})),
            Err("not_found".into()),
            "{protocol}"
        );
    }
}

#[test]
fn a_cursor_that_cannot_be_continued_from_says_so() {
    let mut rig = fakes("claude");
    session(&rig, "a", "claude");
    let mut at = cursor(&rig);
    // Nothing happened, and nothing is waited for longer than asked.
    let start = Instant::now();
    let none = rig.ok("events.since", json!({"cursor": at, "wait_ms": 50}));
    assert_eq!(
        (&none["events"], &none["reset"], &none["cursor"]),
        (&json!([]), &json!(false), &json!(at))
    );
    assert!(
        start.elapsed() >= Duration::from_millis(50) && start.elapsed() < Duration::from_secs(5)
    );

    send(&rig, "a", "hello");
    until(&rig, "the answer", || outcomes(&rig, "a").len() == 1);
    // Only what happened in the conversation that is asked for.
    let other = rig.ok(
        "events.since",
        json!({"cursor": at, "conv": "bot:b", "wait_ms": 0}),
    );
    assert_eq!(other["events"], json!([]));
    assert!(!events(&rig, &mut at).is_empty());

    for cursor in ["nonsense", "another-3"] {
        let reset = rig.ok("events.since", json!({"cursor": cursor, "wait_ms": 5_000}));
        assert_eq!(
            (&reset["reset"], &reset["events"]),
            (&json!(true), &json!([])),
            "{cursor}"
        );
        assert_eq!(reset["cursor"], json!(at));
    }
    // The daemon starts again: what it had to tell is gone, the timeline is not.
    reopen(&mut rig, "claude");
    let reset = rig.ok("events.since", json!({"cursor": at, "wait_ms": 5_000}));
    assert_eq!(reset["reset"], true, "{reset}");
    assert_ne!(reset["cursor"], json!(at));
    assert_eq!(texts(&rig, "a"), ["Hello"]);
    assert_eq!(
        rig.ask("events.since", json!({"conv": "elsewhere"})),
        Err("invalid".into())
    );
    assert_eq!(
        rig.ask("timeline.list", json!({"conv": "bot:nobody"})),
        Err("not_found".into())
    );
}

#[test]
fn a_bot_cannot_follow_conversations_from_its_session() {
    let rig = fakes("claude");
    rig.service().served();
    session(&rig, "a", "claude");
    send(&rig, "a", "hello");
    until(&rig, "the answer", || outcomes(&rig, "a").len() == 1);
    let log = std::fs::read_to_string(rig.tmp.path().join("log")).unwrap();
    let mut lines = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    let env = lines.rfind(|line| line["env"].is_object()).unwrap();
    let address = env["env"]["endpoint"].as_str().unwrap();
    let asks = [
        ("events.since", json!({})),
        ("timeline.list", json!({"conv": "bot:a"})),
        ("timeline.seen", json!({"conv": "bot:a"})),
        ("turn.continue", json!({"bot": "a"})),
    ];
    for (op, params) in asks {
        let mut request = Request::new(op);
        request.params = params.as_object().unwrap().clone();
        let response = ipc::call_session(address, &request).unwrap();
        assert_eq!(
            (response.ok, response.code.as_deref()),
            (false, Some("not_allowed")),
            "{op}"
        );
    }
    // Nor does one that says who it is at the daemon's own endpoint.
    let caller = env["env"]["session"].as_str().unwrap();
    for (op, params) in [
        ("timeline.seen", json!({"conv": "bot:a", "caller": caller})),
        ("turn.continue", json!({"bot": "a", "caller": caller})),
    ] {
        assert_eq!(rig.ask(op, params), Err("not_allowed".into()), "{op}");
    }
}

#[test]
fn what_the_person_writes_into_work_says_how_it_got_there() {
    for protocol in ["claude", "codex", "acp"] {
        let rig = fakes(protocol);
        session(&rig, "a", harness(protocol));
        let first = send(&rig, "a", "<<slow>>");
        until(&rig, "work", || status(&rig, "a") == "working");
        let mut at = cursor(&rig);
        let sent = rig.ok(
            "message.send",
            json!({"bot": "a", "text": "something else"}),
        );
        let second = sent["message"]["message_id"].as_str().unwrap().to_owned();
        until(&rig, "its answer", || {
            outcomes(&rig, "a")
                .last()
                .is_some_and(|last| last == "completed")
        });

        let entry = message(&rig, "a", &second);
        assert_eq!(
            entry["body"]["delivery"], "delivered",
            "{protocol}: {entry}"
        );
        let events = events(&rig, &mut at);
        if protocol == "codex" {
            // It took the message into the turn under way.
            assert_eq!(entry["body"]["steered"], "steered", "{protocol}: {entry}");
            assert_eq!(outcomes(&rig, "a"), ["completed"], "{protocol}");
        } else {
            // They cannot: the turn was stopped for it, and keeps what it had said.
            assert_eq!(
                entry["body"]["steered"], "redirected",
                "{protocol}: {entry}"
            );
            assert_eq!(
                outcomes(&rig, "a"),
                ["redirected", "completed"],
                "{protocol}"
            );
            assert_eq!(texts(&rig, "a"), ["Hel", "Hello"], "{protocol}");
            let ended: Vec<_> = events
                .iter()
                .filter(|event| event["type"] == "turn_ended")
                .collect();
            assert_eq!(
                (&ended[0]["turn"], &ended[0]["outcome"]),
                (&json!(first), &json!("redirected")),
                "{protocol}"
            );
            assert_eq!(ended[1]["turn"], json!(second), "{protocol}");
            assert_eq!(
                timeline(&rig, "bot:a")["continue"],
                Value::Null,
                "{protocol}"
            );
        }
        let marked =
            |event: &&Value| event["type"] == "update" && !event["body"]["steered"].is_null();
        assert_eq!(
            events.iter().filter(marked).count(),
            1,
            "{protocol}: {events:?}"
        );
        assert_eq!(
            message(&rig, "a", &first)["body"].get("steered"),
            None,
            "{protocol}"
        );
    }
}

#[test]
fn what_waits_to_be_allowed_shows_how_it_was_decided() {
    let rig = fakes("claude");
    rig.ok("bot.create", json!({"id": "a"}));
    let ask = |n: usize| {
        send(&rig, "a", "<<ask>>");
        until(&rig, "the question", || status(&rig, "a") == "blocked");
        let asked = where_(&rig, "a", |entry| entry["kind"] == "approval");
        assert_eq!(asked.len(), n, "{asked:?}");
        asked.last().unwrap().clone()
    };
    let state = |id: &Value| where_(&rig, "a", |entry| entry["id"] == *id)[0]["body"].clone();

    let first = ask(1);
    let waiting = rig.ok("approval.list", json!({}))["approvals"].clone();
    assert_eq!(first["id"], waiting[0]["id"], "{first}");
    assert_eq!(first["author"], "bot:a");
    let body = &first["body"];
    assert_eq!(
        (&body["tool"], &body["args"]["command"], &body["state"]),
        (&json!("Bash"), &json!("make"), &json!("pending")),
        "{first}"
    );
    let mut at = cursor(&rig);
    assert_eq!(
        rig.ok("approval.decide", json!({"id": first["id"], "allow": true}))["allowed"],
        true
    );
    until(&rig, "the end of the turn", || {
        outcomes(&rig, "a").len() == 1
    });
    assert_eq!(state(&first["id"])["state"], "allowed");
    let events = events(&rig, &mut at);
    let decided = |event: &&Value| event["type"] == "update" && event["id"] == first["id"];
    assert_eq!(
        events.iter().find(decided).unwrap()["body"]["state"],
        "allowed",
        "{events:?}"
    );

    let second = ask(2);
    let no = json!({"id": second["id"], "allow": false, "reason": "Not on a Friday"});
    rig.ok("approval.decide", no);
    until(&rig, "the end of the turn", || {
        outcomes(&rig, "a").len() == 2
    });
    let body = state(&second["id"]);
    assert_eq!(
        (&body["state"], &body["denied_because"]),
        (&json!("denied"), &json!("Not on a Friday")),
        "{body}"
    );

    // A turn that ends takes its question with it.
    let third = ask(3);
    rig.ok("bot.interrupt", json!({"bot": "a"}));
    until(&rig, "the end of the turn", || {
        outcomes(&rig, "a").len() == 3
    });
    assert_eq!(state(&third["id"])["state"], "expired");
    assert_eq!(rig.ok("approval.list", json!({}))["approvals"], json!([]));
    // The tool that waited for it did not run.
    let tools = where_(&rig, "a", |entry| entry["kind"] == "tool");
    assert_eq!(
        tools.last().unwrap()["body"]["status"],
        "failed",
        "{tools:?}"
    );
}

#[test]
fn a_question_and_what_others_send_are_in_the_conversation() {
    let rig = fakes("claude");
    rig.ok("bot.create", json!({"id": "a"}));
    rig.ok("bot.create", json!({"id": "b"}));
    send(&rig, "a", "<<question>>");
    until(&rig, "the end of the turn", || {
        outcomes(&rig, "a").len() == 1
    });
    let asked = where_(&rig, "a", |entry| entry["kind"] == "choice");
    assert_eq!(asked.len(), 1, "{asked:?}");
    let body = &asked[0]["body"];
    assert_eq!(
        (&body["question"], &body["state"]),
        (&json!("Tea?"), &json!("open")),
        "{asked:?}"
    );
    assert_eq!(body["options"].as_array().unwrap().len(), 2);
    let choice = rig.ok("choice.list", json!({}))["choices"][0]["id"].clone();
    rig.ok("choice.answer", json!({"id": choice, "picked": [0]}));
    let _ = rig.service().flush_bot("a", true);
    until(&rig, "the answer to the pick", || {
        outcomes(&rig, "a").len() == 2
    });
    let asked = where_(&rig, "a", |entry| entry["kind"] == "choice");
    assert_eq!(asked.len(), 1, "{asked:?}");
    let body = &asked[0]["body"];
    assert_eq!(
        (&body["state"], &body["picked"]),
        (&json!("answered"), &json!([0])),
        "{asked:?}"
    );

    // Another bot's message says whose it is, and how far it got.
    let dm = rig.ok(
        "dm",
        json!({"to": "a", "from": "b", "text": "and me", "deliver": true}),
    );
    until(&rig, "the answer to it", || outcomes(&rig, "a").len() == 3);
    let entry = message(&rig, "a", dm["message"]["message_id"].as_str().unwrap());
    assert_eq!(
        (
            &entry["author"],
            &entry["body"]["source"],
            &entry["body"]["delivery"]
        ),
        (&json!("bot:b"), &json!("dm"), &json!("delivered")),
        "{entry}"
    );
    // And what the bot itself sent is in the other one's.
    let theirs = where_(&rig, "b", |entry| {
        entry["author"] == "bot:b" && entry["body"]["text"] == "and me"
    });
    assert_eq!(theirs.len(), 1, "{:?}", entries(&rig, "bot:b"));
}

#[test]
fn only_a_turn_that_broke_can_be_gone_on_with() {
    let mut rig = fakes("claude");
    session(&rig, "a", "claude");
    send(&rig, "a", "<<crash>>");
    until(&rig, "the end of the turn", || {
        outcomes(&rig, "a").len() == 1
    });
    let broke = &turns(&rig, "a")[0];
    assert!(
        ["failed", "disconnected"].contains(&broke["body"]["outcome"].as_str().unwrap()),
        "{broke}"
    );
    let now = timeline(&rig, "bot:a");
    assert_eq!(
        now["continue"],
        json!({"turn": broke["id"], "outcome": broke["body"]["outcome"]})
    );

    let mut at = cursor(&rig);
    let again = rig.ok("turn.continue", json!({"bot": "a"}));
    assert_eq!(again["turn"], broke["id"], "{again}");
    until(&rig, "the end of the next turn", || {
        outcomes(&rig, "a").len() == 2
    });
    assert_eq!(outcomes(&rig, "a")[1], "completed");
    let asked = message(&rig, "a", again["message"]["message_id"].as_str().unwrap());
    assert_eq!(
        (&asked["author"], &asked["body"]["continues"]),
        (&json!("user"), &json!(true)),
        "{asked}"
    );
    assert_eq!(turns(&rig, "a")[0]["body"]["continued"], true);
    let events = events(&rig, &mut at);
    assert!(
        in_order(
            &kinds(&events),
            &["entry", "update", "turn_started", "turn_ended"]
        ),
        "{events:?}"
    );
    // Once, and not with a turn that ended well.
    assert_eq!(timeline(&rig, "bot:a")["continue"], Value::Null);
    assert_eq!(
        rig.ask("turn.continue", json!({"bot": "a"})),
        Err("not_found".into())
    );

    // The daemon ends in the middle of a turn: cut off, with what it had written.
    send(&rig, "a", "<<slow>>");
    until(&rig, "what it writes", || {
        !timeline(&rig, "bot:a")["live"]["parts"]
            .as_array()
            .unwrap()
            .is_empty()
    });
    reopen(&mut rig, "claude");
    assert_eq!(outcomes(&rig, "a")[2], "disconnected");
    let now = timeline(&rig, "bot:a");
    assert_eq!(now["continue"]["outcome"], "disconnected", "{now}");
    assert_eq!(
        (&now["live"]["turn"], &now["live"]["parts"]),
        (&Value::Null, &json!([])),
        "{now}"
    );
    // Whatever the person says next is what counts.
    send(&rig, "a", "never mind");
    assert_eq!(
        rig.ask("turn.continue", json!({"bot": "a"})),
        Err("not_found".into())
    );
}

#[test]
fn a_turn_that_broke_is_not_gone_on_with_once_the_bot_is_at_another() {
    let rig = fakes("claude");
    session(&rig, "a", "claude");
    session(&rig, "b", "claude");
    send(&rig, "a", "<<crash>>");
    until(&rig, "the end of the turn", || {
        outcomes(&rig, "a").len() == 1
    });
    assert!(timeline(&rig, "bot:a")["continue"].is_object());

    // Another bot writes to it, not the person: the turn that begins is a later one.
    rig.ok(
        "dm",
        json!({"to": "a", "from": "b", "text": "<<slow>>", "deliver": true}),
    );
    until(&rig, "the next turn", || {
        timeline(&rig, "bot:a")["live"]["turn"].is_string()
    });
    assert_eq!(timeline(&rig, "bot:a")["continue"], Value::Null);
    assert_eq!(
        rig.ask("turn.continue", json!({"bot": "a"})),
        Err("not_found".into())
    );
}

#[test]
fn stopped_is_said_when_the_stop_is_over() {
    let rig = fakes("claude");
    session(&rig, "a", "claude");
    send(&rig, "a", "<<slow>>");
    until(&rig, "work", || status(&rig, "a") == "working");
    let mut at = cursor(&rig);
    let stopped = rig.ok("bot.stop", json!({"bot": "a"}));
    let events = events(&rig, &mut at);
    assert!(
        in_order(&kinds(&events), &["stopping", "turn_ended", "stopped"]),
        "{events:?}"
    );
    let last = events
        .iter()
        .find(|event| event["type"] == "stopped")
        .unwrap();
    assert_eq!(
        (&last["report"], &last["report"]["stopped"]),
        (&stopped, &json!(true)),
        "{last}"
    );
    assert_eq!(outcomes(&rig, "a"), ["interrupted_by_user"]);
    let now = timeline(&rig, "bot:a");
    assert_eq!(
        (&now["live"]["stopping"], &now["continue"]),
        (&json!(false), &Value::Null),
        "{now}"
    );
}

/// The bot's terminal, started and left as it is.
fn started(rig: &Rig, id: &str) -> String {
    let started = rig.ok("bot.start", json!({"id": id}));
    started["terminal"]["address"].as_str().unwrap().to_owned()
}

#[test]
fn what_a_bot_in_a_terminal_answers_and_does_is_in_its_conversation() {
    let rig = fakes("claude");
    let t = rig.bot("t", json!({"driver": "terminal"}));
    let mut at = cursor(&rig);
    // Somebody follows it.
    assert!(events(&rig, &mut at).is_empty());
    let read = rig.say("t", &t, "What is six times seven?");
    assert!(read.ends_with("six times seven?"), "{read}");
    rig.core.set_status(&t, Status::Working);
    rig.ok("bot.status", json!({"id": "t"}));

    // One of the daemon's tools, as its `mcp` and `tool` commands tell of it.
    let note =
        json!({"bot": "t", "tool": "list_bots", "args": {}, "ok": true, "output": "t", "ms": 12});
    // Not when the person ran it for the bot.
    assert_eq!(rig.ok("tool.note", note.clone())["noted"], false);
    let mut note = note;
    note["caller"] = json!(t);
    assert_eq!(rig.ok("tool.note", note)["noted"], true);
    let tools = where_(&rig, "t", |entry| entry["kind"] == "tool");
    assert_eq!(tools.len(), 1);
    let body = &tools[0]["body"];
    assert_eq!(
        (
            &body["name"],
            &body["status"],
            &body["duration_ms"],
            &body["via"],
            &body["output"]
        ),
        (
            &json!("list_bots"),
            &json!("done"),
            &json!(12),
            &json!("daemon"),
            &json!("t")
        ),
        "{tools:?}"
    );
    // Not its answer, which is no tool to the person, and nothing unknown.
    for tool in ["reply", "rm"] {
        let note = json!({"bot": "t", "tool": tool, "args": {"text": "42"}, "caller": t});
        assert_eq!(rig.ok("tool.note", note)["noted"], false, "{tool}");
    }

    // What it reports of its work is passed on while somebody follows.
    let report = Report {
        reported: true,
        title: Some("Multiplying".into()),
        progress: Some(40),
        ..Report::default()
    };
    rig.core.report(&t, Status::Working, report);
    rig.ok("bot.status", json!({"id": "t"}));

    // Its answer, by the hook of its harness.
    rig.ok("bot.reply", json!({"bot": "t", "text": "It is 42."}));
    rig.core.set_status(&t, Status::Idle);
    rig.ok("bot.status", json!({"id": "t"}));
    assert_eq!(texts(&rig, "t"), ["It is 42."]);
    let said = where_(&rig, "t", |entry| {
        entry["author"] == "bot:t" && entry["kind"] == "text"
    });
    assert_eq!(
        (&said[0]["body"]["via"], &said[0]["body"]["source"]),
        (&json!("hook"), &json!("reply")),
        "{said:?}"
    );
    assert_eq!(said[0]["turn"], tools[0]["turn"], "{said:?}");
    assert_eq!(outcomes(&rig, "t"), ["completed"]);

    let events = events(&rig, &mut at);
    assert!(
        in_order(
            &kinds(&events),
            &[
                "entry",
                "update",
                "turn_started",
                "entry",
                "status",
                "entry",
                "turn_ended"
            ]
        ),
        "{events:?}"
    );
    let told = |event: &&Value| event["type"] == "status" && event["title"] == "Multiplying";
    let told = events
        .iter()
        .find(told)
        .unwrap_or_else(|| panic!("{events:?}"));
    assert_eq!(
        (&told["status"], &told["progress"]),
        (&json!("working"), &json!(40)),
        "{told}"
    );

    // A session's harness reports its tools itself.
    session(&rig, "s", "claude");
    let note = json!({"bot": "s", "tool": "list_bots", "args": {}});
    assert_eq!(rig.ok("tool.note", note)["noted"], false);
}

#[test]
fn what_stood_on_a_screen_is_marked_and_a_message_into_work_redirects() {
    let rig = fakes("claude");
    rig.ok(
        "bot.create",
        json!({"id": "a", "harness": "mine", "command": ["agent"]}),
    );
    let t = started(&rig, "a");
    rig.core.print(&t, "Welcome.\n> ");
    let first = rig.ok(
        "message.send",
        json!({"bot": "a", "text": "What is six times seven?"}),
    );
    assert_eq!(
        json!(rig.service().flush_bot("a", true).unwrap())["outcome"],
        "not_ready"
    );
    rig.advance(SETTLE);
    assert_eq!(
        json!(rig.service().flush_bot("a", true).unwrap())["outcome"],
        "delivered"
    );
    let look = || drop(rig.ok("bot.status", json!({"id": "a"})));
    rig.core.print(&t, "Thinking...\n");
    look();
    rig.advance(STILL - 1);
    look();
    rig.core.print(&t, "It is 42.\n> ");
    look();
    rig.advance(STILL);
    look();
    // A guess at its answer, and said to be one.
    let said = where_(&rig, "a", |entry| {
        entry["author"] == "bot:a" && entry["kind"] == "text"
    });
    assert_eq!(said.len(), 1, "{:?}", entries(&rig, "bot:a"));
    let body = &said[0]["body"];
    assert!(
        body["text"].as_str().unwrap().contains("It is 42."),
        "{said:?}"
    );
    assert_eq!(
        (&body["screen"], &body["via"]),
        (&json!(true), &json!("screen")),
        "{said:?}"
    );
    assert_eq!(outcomes(&rig, "a"), ["completed"]);

    // It works, and the person writes: typed at once, its work is stopped for it.
    let second = rig.ok(
        "message.send",
        json!({"bot": "a", "text": "Count to a million", "deliver": true}),
    );
    assert_eq!(second["delivery"]["outcome"], "delivered", "{second}");
    rig.core.print(&t, "1 2 3\n");
    let mut at = cursor(&rig);
    let third = rig.ok(
        "message.send",
        json!({"bot": "a", "text": "Stop at ten instead"}),
    );
    assert_eq!(third["delivery"]["outcome"], "delivered", "{third}");
    assert_eq!(rig.core.state().terminals[&t].interrupts, 1);
    let id = |sent: &Value| sent["message"]["message_id"].as_str().unwrap().to_owned();
    assert_eq!(
        message(&rig, "a", &id(&third))["body"]["steered"],
        "redirected"
    );
    assert_eq!(
        message(&rig, "a", &id(&second))["body"].get("steered"),
        None
    );
    assert_eq!(message(&rig, "a", &id(&first))["body"].get("steered"), None);
    assert_eq!(outcomes(&rig, "a"), ["completed", "redirected"]);
    let events = events(&rig, &mut at);
    assert!(
        in_order(
            &kinds(&events),
            &["entry", "turn_ended", "update", "turn_started"]
        ),
        "{events:?}"
    );
    // What it had on its screen when it was stopped is no answer.
    assert_eq!(
        where_(&rig, "a", |entry| entry["author"] == "bot:a"
            && entry["kind"] == "text")
        .len(),
        1
    );
}

#[test]
fn what_was_said_before_there_was_a_timeline_is_in_it() {
    let mut rig = fakes("claude");
    let t = rig.bot("t", json!({"driver": "terminal"}));
    rig.ok("bot.create", json!({"id": "b"}));
    rig.say("t", &t, "What is six times seven?");
    rig.ok("bot.reply", json!({"bot": "t", "text": "It is 42."}));
    rig.ok("dm", json!({"to": "t", "from": "b", "text": "and me"}));
    rig.ok(
        "room.create",
        json!({"id": "r", "members": ["t", "b"], "default_host": "t"}),
    );
    rig.ok("room.send", json!({"room": "r", "text": "Hello, @t"}));
    rig.ok(
        "room.send",
        json!({"room": "r", "from": "t", "text": "Hello", "hop": 1}),
    );
    // What the store knows of: everything but how the turns ended.
    let of_store = |rig: &Rig, conv: &str| -> Vec<Value> {
        let all = entries(rig, conv)
            .into_iter()
            .filter(|entry| entry["kind"] != "system");
        let known = all.map(|mut entry| {
            // How an answer got here is not in the store.
            entry["body"].as_object_mut().unwrap().remove("via");
            json!([
                entry["id"],
                entry["author"],
                entry["kind"],
                entry["at"],
                entry["body"]
            ])
        });
        known.collect()
    };
    let before = (
        of_store(&rig, "bot:t"),
        of_store(&rig, "bot:b"),
        of_store(&rig, "room:r"),
    );
    // With what was said to it in the room, and not all that it is told around it.
    assert_eq!(before.0.len(), 4, "{before:?}");
    assert_eq!(
        before.0[3][4],
        json!({"delivery": "queued", "source": "room", "room": "r", "text": "Hello, @t"})
    );
    assert_eq!(before.2.len(), 2, "{before:?}");
    let room = entries(&rig, "room:r");
    assert_eq!(
        (&room[0]["author"], &room[1]["author"]),
        (&json!("user"), &json!("bot:t")),
        "{room:?}"
    );
    assert_eq!(room[1]["body"]["text"], "Hello");

    // As a home from before this build: no timeline at all.
    rig.service = None;
    std::fs::remove_dir_all(rig.tmp.path().join(".state/timeline")).unwrap();
    reopen(&mut rig, "claude");
    let after = (
        of_store(&rig, "bot:t"),
        of_store(&rig, "bot:b"),
        of_store(&rig, "room:r"),
    );
    assert_eq!(before, after);
    // Once: started again, nothing is there twice.
    reopen(&mut rig, "claude");
    assert_eq!(of_store(&rig, "bot:t"), before.0);

    // With a bot or a room goes what was said there.
    let file = |name: &str| rig.tmp.path().join(".state/timeline").join(name);
    assert!(file("bot-t.jsonl").exists() && file("room-r.jsonl").exists());
    rig.ok("room.delete", json!({"id": "r"}));
    rig.ok("bot.delete", json!({"id": "t", "kill_terminal": true}));
    assert!(!file("bot-t.jsonl").exists() && !file("room-r.jsonl").exists());
    assert_eq!(
        rig.ask("timeline.list", json!({"conv": "bot:t"})),
        Err("not_found".into())
    );
    // One of the same name begins anew.
    rig.ok("bot.create", json!({"id": "t"}));
    assert_eq!(entries(&rig, "bot:t"), Vec::<Value>::new());
}

#[test]
fn the_daemon_knows_up_to_where_the_person_has_seen() {
    let mut rig = fakes("claude");
    let t = rig.bot("t", json!({"driver": "terminal"}));
    rig.ok("bot.create", json!({"id": "b"}));
    let none = rig.ok("timeline.seen", json!({}));
    assert_eq!(none, json!({"seen": {}, "last": {"bot:b": 0, "bot:t": 0}}));
    rig.say("t", &t, "What is six times seven?");
    rig.ok("bot.reply", json!({"bot": "t", "text": "It is 42."}));
    let answer = where_(&rig, "t", |entry| entry["author"] == "bot:t")[0]["seq"].clone();
    // What the person wrote themselves is not unread, the answer is.
    let now = timeline(&rig, "bot:t");
    assert_eq!((&now["seen"], &now["last"]), (&json!(0), &answer), "{now}");

    let mut at = cursor(&rig);
    let seen = rig.ok("timeline.seen", json!({"conv": "bot:t"}));
    let end = entries(&rig, "bot:t").last().unwrap()["seq"].clone();
    assert_eq!(seen["seen"], json!({"bot:t": end}), "{seen}");
    let told = events(&rig, &mut at);
    assert_eq!(kinds(&told), ["seen"]);
    assert_eq!((&told[0]["conv"], &told[0]["seq"]), (&json!("bot:t"), &end));
    // Never back, and never past the end.
    rig.ok("timeline.seen", json!({"conv": "bot:t", "seq": 1}));
    assert_eq!(
        rig.ok("timeline.seen", json!({"conv": "bot:t", "seq": 999}))["seen"]["bot:t"],
        end
    );
    assert!(events(&rig, &mut at).is_empty());
    reopen(&mut rig, "claude");
    assert_eq!(timeline(&rig, "bot:t")["seen"], end);

    // A page of it, oldest first, and the one before.
    let page = rig.ok("timeline.list", json!({"conv": "bot:t", "limit": 1}));
    assert_eq!(
        (page["entries"].as_array().unwrap().len(), &page["more"]),
        (1, &json!(true))
    );
    let before = &page["entries"][0]["seq"];
    let earlier = rig.ok(
        "timeline.list",
        json!({"conv": "bot:t", "limit": 50, "before": before}),
    );
    let earlier = earlier["entries"].as_array().unwrap();
    assert!(
        !earlier.is_empty()
            && earlier
                .iter()
                .all(|entry| entry["seq"].as_u64() < before.as_u64())
    );
}
